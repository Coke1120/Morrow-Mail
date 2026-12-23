//! RFC 8058 One-Click unsubscribe verification and credential-free HTTP POST transport.

use std::{
    collections::HashSet,
    fs,
    io::Read,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, OnceLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::{Host, Url};

use crate::list::{self, is_loopback_http, Metadata};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_SOURCE_JSON_BYTES: usize = MAX_SOURCE_BYTES + 1024 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_DNS_ANSWERS: usize = 64;
const MAX_DNS_THREADS: usize = 8;
const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const ONE_CLICK_BODY: &str = "List-Unsubscribe=One-Click";

static ACTIVE_DNS_THREADS: AtomicUsize = AtomicUsize::new(0);
static HTTP_REACTOR: OnceLock<Result<tokio::runtime::Handle, ()>> = OnceLock::new();
static LOOPBACK_VERIFY_CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();

fn http_reactor_handle() -> Option<&'static tokio::runtime::Handle> {
    HTTP_REACTOR
        .get_or_init(|| {
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let spawned = std::thread::Builder::new()
                .name("morrow-unsub-http-reactor".to_owned())
                .spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        let _ = ready_tx.send(Err(()));
                        return;
                    };
                    let handle = rt.handle().clone();
                    if ready_tx.send(Ok(handle)).is_err() {
                        return;
                    }
                    rt.block_on(std::future::pending::<()>());
                });
            if spawned.is_err() {
                return Err(());
            }
            ready_rx.recv().unwrap_or(Err(()))
        })
        .as_ref()
        .ok()
}

fn run_http_future<F, T>(fut: F) -> Option<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handle = http_reactor_handle()?;
    let (tx, rx) = mpsc::sync_channel(1);
    handle.spawn(async move {
        let out = fut.await;
        let _ = tx.send(out);
    });
    rx.recv().ok()
}

fn loopback_verify_client() -> Option<&'static reqwest::Client> {
    LOOPBACK_VERIFY_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(5))
                .no_proxy()
                .build()
                .ok()
        })
        .as_ref()
}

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

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    let _ = meta;
    false
}

fn apply_nofollow_open_flags(opts: &mut fs::OpenOptions) {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0x0100 | 0x0004); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0o100000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn read_regular_nofollow_bounded(
    base_dir: &Path,
    rel_path: &Path,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let base_meta = fs::symlink_metadata(base_dir).ok()?;
    if !base_meta.is_dir() || base_meta.file_type().is_symlink() || is_reparse_point(&base_meta) {
        return None;
    }
    let mut parts = Vec::new();
    for component in rel_path.components() {
        match component {
            Component::Normal(seg) => parts.push(seg),
            _ => return None,
        }
    }
    let (file_part, dir_parts) = parts.split_last()?;
    let mut cur = base_dir.to_path_buf();
    for dir_part in dir_parts {
        cur.push(dir_part);
        let dmeta = fs::symlink_metadata(&cur).ok()?;
        if !dmeta.is_dir() || dmeta.file_type().is_symlink() || is_reparse_point(&dmeta) {
            return None;
        }
    }
    cur.push(file_part);
    let lmeta = fs::symlink_metadata(&cur).ok()?;
    if !lmeta.is_file()
        || lmeta.file_type().is_symlink()
        || is_reparse_point(&lmeta)
        || lmeta.len() > max_bytes as u64
    {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if lmeta.nlink() != 1 {
            return None;
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    apply_nofollow_open_flags(&mut opts);
    let file = opts.open(&cur).ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.is_file() || is_reparse_point(&fmeta) || fmeta.len() > max_bytes as u64 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fmeta.nlink() != 1 || fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return None;
        }
    }
    #[cfg(windows)]
    if fmeta.len() != lmeta.len() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    (buf.len() <= max_bytes).then_some(buf)
}

pub fn validate_source_record(
    record: &SourceRecord,
    account_id: &str,
    email_id: &str,
) -> Result<(), UnsubscribeError> {
    if !valid_id(account_id) || !valid_id(email_id) {
        return Err(UnsubscribeError::Unavailable(
            "Select a message in its owning mailbox.",
        ));
    }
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
    Ok(())
}

fn source_json_exists_nofollow_check(
    profile_dir: &Path,
    email_id: &str,
) -> Result<bool, UnsubscribeError> {
    if !valid_id(email_id) {
        return Err(UnsubscribeError::Unavailable(
            "Select a message in its owning mailbox.",
        ));
    }
    let dir_path = profile_dir.join("unsubscribe-sources");
    match fs::symlink_metadata(&dir_path) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
                return Err(UnsubscribeError::Unavailable(
                    "This message has no supported unsubscribe option.",
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => {
            return Err(UnsubscribeError::Unavailable(
                "This message has no supported unsubscribe option.",
            ));
        }
    }
    let file_path = dir_path.join(format!("{email_id}.json"));
    match fs::symlink_metadata(&file_path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        )),
    }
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
    let rel = PathBuf::from("unsubscribe-sources").join(format!("{email_id}.json"));
    let Some(bytes) = read_regular_nofollow_bounded(profile_dir, &rel, MAX_SOURCE_JSON_BYTES)
    else {
        return Err(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        ));
    };
    let Ok(record) = serde_json::from_slice::<SourceRecord>(&bytes) else {
        return Err(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        ));
    };
    validate_source_record(&record, account_id, email_id)?;
    Ok(record)
}

fn resolve_raw_bytes(profile_dir: &Path, record: &SourceRecord) -> Option<Vec<u8>> {
    if let Some(raw) = &record.raw_message {
        let bytes = raw.as_bytes();
        return (bytes.len() <= MAX_SOURCE_BYTES).then(|| bytes.to_vec());
    }
    let rel = record.raw_path.as_deref()?;
    read_regular_nofollow_bounded(profile_dir, Path::new(rel), MAX_SOURCE_BYTES)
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
    let header_scan = &raw[..raw.len().min(MAX_HEADER_BYTES + 4)];
    let header_end = header_scan.windows(4).position(|w| w == b"\r\n\r\n")?;
    if header_end > MAX_HEADER_BYTES {
        return None;
    }
    let header_bytes = &raw[..header_end];
    for line in header_bytes.split(|&b| b == b'\n') {
        if line.len() + 1 > MAX_LINE_BYTES {
            return None;
        }
    }
    let url = if allow_loopback_url {
        list::dkim_candidate_with_loopback(raw, true)?
    } else {
        list::dkim_candidate(raw)?
    };
    let body_bytes = &raw[header_end + 4..];

    let mut dkim_headers: Vec<String> = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    for raw_line in split_crlf(header_bytes) {
        if raw_line.first().is_some_and(|&b| matches!(b, b' ' | b'\t')) {
            if let Some(buf) = &mut current {
                buf.push(b' ');
                buf.extend_from_slice(trim_ascii_wsp(raw_line));
            }
            continue;
        }
        if let Some(prev) = current.take() {
            if let Ok(s) = String::from_utf8(prev) {
                dkim_headers.push(s);
            }
        }
        if let Some(colon) = raw_line.iter().position(|&b| b == b':') {
            let name = &raw_line[..colon];
            let val = &raw_line[colon + 1..];
            if name.eq_ignore_ascii_case(b"dkim-signature") {
                current = Some(trim_ascii_wsp(val).to_vec());
            }
        }
    }
    if let Some(last) = current.take() {
        if let Ok(s) = String::from_utf8(last) {
            dkim_headers.push(s);
        }
    }

    let from_domain = extract_from_domain(header_bytes);
    for dkim in dkim_headers {
        if let Some(domain) = verify_single_dkim(
            &dkim,
            header_bytes,
            body_bytes,
            now_secs,
            dkim_verify_endpoint,
            from_domain.as_deref(),
        ) {
            return Some((url, domain));
        }
    }
    None
}

fn extract_from_domain(header_bytes: &[u8]) -> Option<String> {
    let mut from_headers: Vec<Vec<u8>> = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    for raw_line in split_crlf(header_bytes) {
        if raw_line.first().is_some_and(|&b| matches!(b, b' ' | b'\t')) {
            if let Some(buf) = &mut current {
                buf.push(b' ');
                buf.extend_from_slice(trim_ascii_wsp(raw_line));
            }
            continue;
        }
        if let Some(prev) = current.take() {
            from_headers.push(prev);
        }
        if let Some(colon) = raw_line.iter().position(|&b| b == b':') {
            if raw_line[..colon].eq_ignore_ascii_case(b"from") {
                current = Some(trim_ascii_wsp(&raw_line[colon + 1..]).to_vec());
            }
        }
    }
    if let Some(last) = current.take() {
        from_headers.push(last);
    }
    if from_headers.len() != 1 {
        return None;
    }
    let decoded = String::from_utf8_lossy(&from_headers[0]);
    let mut in_quote = false;
    let mut comment_depth = 0usize;
    let mut escaped = false;
    let mut angle_start = None;
    let mut angle_end = None;
    let mut unquoted = String::new();
    for (idx, ch) in decoded.char_indices() {
        if comment_depth > 0 {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '(' {
                comment_depth += 1;
            } else if ch == ')' {
                comment_depth -= 1;
            }
            continue;
        }
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        if angle_end.is_some() {
            if ch == '(' {
                comment_depth = 1;
                continue;
            }
            if ch.is_ascii_whitespace() {
                continue;
            }
            return None;
        }
        match ch {
            '"' => in_quote = true,
            '(' => comment_depth = 1,
            ',' => return None,
            ';' if angle_start.is_none() => return None,
            '<' => {
                if angle_start.is_some() {
                    return None;
                }
                angle_start = Some(idx + 1);
            }
            '>' => {
                if angle_start.is_none() || angle_end.is_some() {
                    return None;
                }
                angle_end = Some(idx);
            }
            _ => {
                if angle_start.is_none() {
                    unquoted.push(ch);
                }
            }
        }
    }
    if in_quote || comment_depth > 0 {
        return None;
    }
    let addr = match (angle_start, angle_end) {
        (Some(start), Some(end)) => {
            if unquoted
                .chars()
                .any(|c| matches!(c, '@' | '<' | '>' | '\\'))
            {
                return None;
            }
            decoded[start..end].trim()
        }
        (None, None) => unquoted.trim(),
        _ => return None,
    };
    let (_, domain) = addr.rsplit_once('@')?;
    if addr.chars().filter(|&c| c == '@').count() != 1 {
        return None;
    }
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty()
        || !domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return None;
    }
    Some(domain)
}

fn domains_aligned(dkim_domain: &str, from_domain: &str) -> bool {
    let d = dkim_domain
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let f = from_domain
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if d.is_empty()
        || f.is_empty()
        || !d
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return false;
    }
    if d == f {
        return true;
    }
    let is_subdomain = |sub: &str, parent: &str| {
        parent.contains('.')
            && sub.len() > parent.len()
            && sub.ends_with(parent)
            && sub.as_bytes()[sub.len() - parent.len() - 1] == b'.'
    };
    is_subdomain(&d, &f) || is_subdomain(&f, &d)
}

fn verify_single_dkim(
    dkim_val: &str,
    header_bytes: &[u8],
    body_bytes: &[u8],
    now_secs: u64,
    dkim_verify_endpoint: Option<&str>,
    from_domain: Option<&str>,
) -> Option<String> {
    let mut version = None;
    let mut algo = None;
    let mut domain = None;
    let mut selector = None;
    let mut canon = "simple/simple";
    let mut signed_headers = None;
    let mut bh = None;
    let mut sig = None;
    let mut timestamp = None;
    let mut exp = None;
    let mut auid = None;

    let mut seen_tags = HashSet::new();

    for part in dkim_val.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (k, v) = part.split_once('=')?;
        let key = k.trim();
        let val = v.trim();
        if key.is_empty() || !seen_tags.insert(key) {
            return None;
        }
        match key {
            "v" => version = Some(val),
            "a" => algo = Some(val),
            "d" => domain = Some(val),
            "i" => auid = Some(val),
            "s" => selector = Some(val),
            "c" => canon = val,
            "h" => signed_headers = Some(val),
            "bh" => bh = Some(val.replace([' ', '\t', '\r', '\n'], "")),
            "b" => sig = Some(val.replace([' ', '\t', '\r', '\n'], "")),
            "l" => return None, // Never allow canonBodyLengthLimited signatures
            "t" => {
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                timestamp = Some(val.parse::<u64>().ok()?);
            }
            "x" => {
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                exp = Some(val.parse::<u64>().ok()?);
            }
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
    if !from_domain.is_some_and(|from| domains_aligned(domain, from)) {
        return None;
    }
    if let Some(raw_auid) = auid {
        let cleaned = raw_auid.replace([' ', '\t'], "");
        let (_, auid_dom_raw) = cleaned.rsplit_once('@')?;
        let auid_dom = auid_dom_raw.trim_end_matches('.').to_ascii_lowercase();
        let d_norm = domain.trim().trim_end_matches('.').to_ascii_lowercase();
        if auid_dom.is_empty()
            || !auid_dom.contains('.')
            || auid_dom.starts_with('.')
            || auid_dom.contains("..")
            || !auid_dom
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        {
            return None;
        }
        let auid_aligned = auid_dom == d_norm
            || (auid_dom.len() > d_norm.len()
                && auid_dom.ends_with(&d_norm)
                && auid_dom.as_bytes()[auid_dom.len() - d_norm.len() - 1] == b'.');
        if !auid_aligned {
            return None;
        }
    }
    let selector = selector.filter(|s| !s.is_empty())?;
    if exp.is_some_and(|x| x <= now_secs) {
        return None;
    }
    if let (Some(ts), Some(x)) = (timestamp, exp) {
        if x <= ts {
            return None;
        }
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

    let (header_canon, body_canon) = match canon.split_once('/') {
        Some((header, body)) => (header, body),
        None => (canon, "simple"),
    };
    if !matches!(header_canon, "simple" | "relaxed") || !matches!(body_canon, "simple" | "relaxed")
    {
        return None;
    }
    let computed_bh = canonicalize_body_sha256(body_bytes, body_canon)?;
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

fn split_crlf(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    struct SplitCrlf<'a>(Option<&'a [u8]>);
    impl<'a> Iterator for SplitCrlf<'a> {
        type Item = &'a [u8];
        fn next(&mut self) -> Option<&'a [u8]> {
            let rest = self.0?;
            if let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") {
                self.0 = Some(&rest[pos + 2..]);
                Some(&rest[..pos])
            } else {
                self.0 = None;
                Some(rest)
            }
        }
    }
    SplitCrlf(Some(bytes))
}

fn trim_ascii_wsp(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    trim_end_ascii_wsp(bytes)
}

fn trim_end_ascii_wsp(mut bytes: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn trim_end_wsp(mut bytes: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = bytes.split_last() {
        if matches!(last, b' ' | b'\t') {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

#[cfg(test)]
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
            let mut lines: Vec<Vec<u8>> = Vec::new();
            for raw_line in split_crlf(body) {
                let trimmed_end = trim_end_wsp(raw_line);
                let mut collapsed = Vec::with_capacity(trimmed_end.len());
                let mut prev_ws = false;
                for &b in trimmed_end {
                    if matches!(b, b' ' | b'\t') {
                        if !prev_ws {
                            collapsed.push(b' ');
                            prev_ws = true;
                        }
                    } else {
                        collapsed.push(b);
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
            let mut out = lines.join(b"\r\n".as_slice());
            out.extend_from_slice(b"\r\n");
            Some(out)
        }
        _ => None,
    }
}

/// Stream RFC 6376 `simple` or `relaxed` body canonicalization directly into SHA-256
/// without allocating intermediate line or full-body buffers.
fn canonicalize_body_sha256(body: &[u8], mode: &str) -> Option<[u8; 32]> {
    match mode {
        "simple" => {
            let mut trimmed = body;
            while trimmed.ends_with(b"\r\n") {
                trimmed = &trimmed[..trimmed.len() - 2];
            }
            let mut hasher = Sha256::new();
            hasher.update(trimmed);
            hasher.update(b"\r\n");
            Some(hasher.finalize())
        }
        "relaxed" => {
            let mut hasher = Sha256::new();
            let mut pending_empty_lines: usize = 0;
            for raw_line in split_crlf(body) {
                let trimmed_end = trim_end_wsp(raw_line);
                if trimmed_end.is_empty() {
                    pending_empty_lines += 1;
                    continue;
                }
                for _ in 0..pending_empty_lines {
                    hasher.update(b"\r\n");
                }
                pending_empty_lines = 0;

                let mut i = 0;
                while i < trimmed_end.len() {
                    if matches!(trimmed_end[i], b' ' | b'\t') {
                        hasher.update(b" ");
                        while i < trimmed_end.len() && matches!(trimmed_end[i], b' ' | b'\t') {
                            i += 1;
                        }
                    } else {
                        let start = i;
                        while i < trimmed_end.len() && !matches!(trimmed_end[i], b' ' | b'\t') {
                            i += 1;
                        }
                        hasher.update(&trimmed_end[start..i]);
                    }
                }
                hasher.update(b"\r\n");
            }
            Some(hasher.finalize())
        }
        _ => None,
    }
}

async fn read_bounded_response(mut resp: reqwest::Response, max_bytes: usize) -> Option<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return None;
    }
    let mut buf = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return None;
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => return Some(buf),
            Err(_) => return None,
        }
    }
}

struct DnsThreadGuard;

impl Drop for DnsThreadGuard {
    fn drop(&mut self) {
        ACTIVE_DNS_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn acquire_dns_slot(counter: &AtomicUsize, limit: usize) -> bool {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= limit {
            return false;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

fn system_dns_lookup(host: &str, port: u16) -> Result<Vec<SocketAddr>, ()> {
    if !acquire_dns_slot(&ACTIVE_DNS_THREADS, MAX_DNS_THREADS) {
        return Err(());
    }
    let guard = DnsThreadGuard;
    let target = (host.to_string(), port);
    let (tx, rx) = mpsc::channel();
    if std::thread::Builder::new()
        .name("morrow-unsub-dns".to_owned())
        .spawn(move || {
            let _guard = guard;
            let res = target
                .to_socket_addrs()
                .map(|iter| iter.collect::<Vec<_>>());
            let _ = tx.send(res);
        })
        .is_err()
    {
        return Err(());
    }
    match rx.recv_timeout(DNS_TIMEOUT) {
        Ok(Ok(addrs)) => Ok(addrs),
        _ => Err(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DnsPreflight {
    LoopbackTest,
    Pinned {
        host: String,
        addrs: Vec<SocketAddr>,
        is_domain: bool,
    },
}

fn check_public_dns_with<F>(
    raw_url: &str,
    allow_loopback_url: bool,
    lookup: F,
) -> Result<DnsPreflight, ()>
where
    F: FnOnce(&str, u16) -> Result<Vec<SocketAddr>, ()>,
{
    if allow_loopback_url && is_loopback_http(raw_url) {
        return Ok(DnsPreflight::LoopbackTest);
    }
    if list::safe_uri(raw_url).is_none() || !raw_url.starts_with("https://") {
        return Err(());
    }
    let parsed = Url::parse(raw_url).map_err(|_| ())?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(());
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    match parsed.host().ok_or(())? {
        Host::Ipv4(v4) => {
            let ip = IpAddr::V4(v4);
            if !list::public_ip(ip) {
                return Err(());
            }
            Ok(DnsPreflight::Pinned {
                host: v4.to_string(),
                addrs: vec![SocketAddr::new(ip, port)],
                is_domain: false,
            })
        }
        Host::Ipv6(v6) => {
            let ip = IpAddr::V6(v6);
            if !list::public_ip(ip) {
                return Err(());
            }
            Ok(DnsPreflight::Pinned {
                host: v6.to_string(),
                addrs: vec![SocketAddr::new(ip, port)],
                is_domain: false,
            })
        }
        Host::Domain(domain) => {
            let answers = lookup(domain, port)?;
            if answers.is_empty() || answers.len() > MAX_DNS_ANSWERS {
                return Err(());
            }
            let mut addrs = Vec::with_capacity(answers.len());
            for addr in &answers {
                if let SocketAddr::V6(v6) = addr {
                    if v6.scope_id() != 0 {
                        return Err(());
                    }
                }
                if !list::public_ip(addr.ip()) {
                    return Err(());
                }
                addrs.push(SocketAddr::new(addr.ip(), port));
            }
            Ok(DnsPreflight::Pinned {
                host: domain.to_string(),
                addrs,
                is_domain: true,
            })
        }
    }
}

fn check_public_dns(raw_url: &str, allow_loopback_url: bool) -> Result<DnsPreflight, ()> {
    check_public_dns_with(raw_url, allow_loopback_url, system_dns_lookup)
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
    let Some(client) = loopback_verify_client().cloned() else {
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
    let endpoint = endpoint.to_owned();
    run_http_future(async move {
        let Ok(resp) = client
            .post(&endpoint)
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
        let Some(bytes) = read_bounded_response(resp, MAX_RESPONSE_BYTES).await else {
            return false;
        };
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("valid").and_then(Value::as_bool))
            == Some(true)
    })
    .unwrap_or(false)
}

pub fn post_one_click(
    url: &str,
    allow_loopback_url: bool,
    check_current: impl Fn() -> bool,
) -> Value {
    let safe = if allow_loopback_url {
        is_loopback_http(url) || (list::safe_uri(url).is_some() && url.starts_with("https://"))
    } else {
        list::safe_uri(url).is_some() && url.starts_with("https://")
    };
    if !safe {
        return json!({
            "status": "error",
            "issued": false,
            "reason": "unsafe-destination",
            "message": "The request was stopped before it was sent. Reopen the message to review again."
        });
    }
    let Ok(dns) = check_public_dns(url, allow_loopback_url) else {
        return json!({
            "status": "error",
            "issued": false,
            "reason": "unsafe-dns",
            "message": "The request was stopped before it was sent. Reopen the message to review again."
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
    if http_reactor_handle().is_none() {
        return json!({
            "status": "error",
            "issued": false,
            "message": "Could not initialize HTTP runtime."
        });
    }
    let mut client_builder = reqwest::Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .no_proxy();
    if let DnsPreflight::Pinned {
        host,
        addrs,
        is_domain: true,
    } = dns
    {
        client_builder = client_builder.resolve_to_addrs(&host, &addrs);
    }
    let Ok(client) = client_builder.build() else {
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

    let url = url.to_owned();
    // One single POST, no redirects, no cookies, no credentials, zero retries.
    run_http_future(async move {
        match client
            .post(&url)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "*/*")
            .body(ONE_CLICK_BODY)
            .send()
            .await
        {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if read_bounded_response(resp, MAX_RESPONSE_BYTES)
                    .await
                    .is_none()
                {
                    return json!({
                        "status": "uncertain",
                        "issued": true,
                        "message": "The request may have reached the sender. No retry or fallback was made; removal is not confirmed."
                    });
                }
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
    .unwrap_or_else(|| {
        json!({
            "status": "uncertain",
            "issued": true,
            "message": "The request may have reached the sender. No retry or fallback was made; removal is not confirmed."
        })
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
    execute_unsubscribe_with_live(
        profile_dir,
        account_id,
        email_id,
        confirmed,
        allow_loopback_url,
        &mut |_, _| {
            Err(UnsubscribeError::Unavailable(
                "This message has no supported unsubscribe option.",
            ))
        },
        &mut |_| None,
        open_external,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn execute_unsubscribe_with_live(
    profile_dir: &Path,
    account_id: &str,
    email_id: &str,
    confirmed: bool,
    allow_loopback_url: bool,
    load_fallback: &mut dyn FnMut(&str, &str) -> Result<SourceRecord, UnsubscribeError>,
    fetch_raw_fallback: &mut dyn FnMut(&SourceRecord) -> Option<Vec<u8>>,
    open_external: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<Value, UnsubscribeError> {
    if !valid_id(account_id) || !valid_id(email_id) {
        return Err(UnsubscribeError::Unavailable(
            "Select a message in its owning mailbox.",
        ));
    }
    let use_file = source_json_exists_nofollow_check(profile_dir, email_id)?;
    let initial = if use_file {
        load_source(profile_dir, account_id, email_id)?
    } else {
        let rec = load_fallback(account_id, email_id)?;
        validate_source_record(&rec, account_id, email_id)?;
        rec
    };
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
    let load_fallback_cell = std::cell::RefCell::new(load_fallback);
    let check_current = || -> bool {
        let latest = if use_file {
            load_source(profile_dir, account_id, email_id).ok()
        } else {
            let Ok(mut cb) = load_fallback_cell.try_borrow_mut() else {
                return false;
            };
            (*cb)(account_id, email_id)
                .ok()
                .filter(|r| validate_source_record(r, account_id, email_id).is_ok())
        };
        latest.is_some_and(|row| source_stamp(&row) == stamp)
    };

    let now_secs = initial.now_epoch_secs.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    });

    let mut fallback_reason: Option<&'static str> = None;
    let has_https_one_click = meta.one_click
        && meta
            .urls
            .iter()
            .any(|u| u.starts_with("https:") || (allow_loopback_url && is_loopback_http(u)));
    if has_https_one_click {
        let fetched_raw = if initial_raw.is_some() {
            None
        } else {
            fetch_raw_fallback(&initial)
        };
        let raw_opt = initial_raw.as_deref().or(fetched_raw.as_deref());
        let verified = raw_opt
            .and_then(|raw| {
                verify_one_click_bytes(
                    raw,
                    now_secs,
                    initial.dkim_verify_endpoint.as_deref(),
                    allow_loopback_url,
                )
            })
            .filter(|(verified_url, _)| meta.urls.iter().any(|u| u == verified_url));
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
    // Always re-validate cached URIs via list::safe_uri (matching list::project_action).
    let mailto_choice = meta
        .urls
        .iter()
        .filter_map(|u| list::safe_uri(u))
        .find(|u| u.starts_with("mailto:"));
    if let Some(mailto_url) = mailto_choice {
        let (to, subject, text) = parse_mailto_fields(&mailto_url);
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

    let web_url = meta.urls.iter().find_map(|u| {
        if allow_loopback_url && is_loopback_http(u) {
            (safe_text(u, 2048)
                && !u
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '\\' | '<' | '>' | '#')))
            .then(|| u.clone())
        } else {
            list::safe_uri(u).filter(|s| s.starts_with("https://"))
        }
    });
    let Some(web_url) = web_url else {
        if meta
            .urls
            .iter()
            .any(|u| u.starts_with("https://") || (allow_loopback_url && is_loopback_http(u)))
        {
            return Ok(json!({
                "status": "error",
                "message": "Could not safely open this unsubscribe option. Nothing was sent by Morrow."
            }));
        }
        return Err(UnsubscribeError::Unavailable(
            "This message has no supported unsubscribe option.",
        ));
    };
    if check_public_dns(&web_url, allow_loopback_url).is_err() {
        return Ok(json!({
            "status": "error",
            "message": "Could not safely open this unsubscribe option. Nothing was sent by Morrow."
        }));
    }
    if !check_current() {
        return Ok(json!({
            "status": "stale",
            "message": "The mailbox or message changed. Reopen it before trying again."
        }));
    }
    if open_external(&web_url).is_err() {
        return Ok(json!({
            "status": "uncertain",
            "secure": web_url.starts_with("https://"),
            "fallbackReason": fallback_reason,
            "message": "The browser may have opened. Check it before trying again; unsubscribe completion is not confirmed."
        }));
    }
    Ok(json!({
        "status": "opened",
        "secure": web_url.starts_with("https://"),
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
    if input.is_empty() {
        return None;
    }
    let raw = input.as_bytes();
    let pad_len = raw.iter().rev().take_while(|&&b| b == b'=').count();
    if pad_len > 2 {
        return None;
    }
    let bytes = &raw[..raw.len() - pad_len];
    if bytes.contains(&b'=') || (pad_len > 0 && !raw.len().is_multiple_of(4)) {
        return None;
    }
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

/// Streaming pure-Rust FIPS 180-4 SHA-256 hasher (avoids adding external crypto deps).
struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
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

    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(&mut self, chunk: &[u8; 64]) {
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
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = self.h;
        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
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
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
            data = &data[need..];
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for chunk in chunks {
            self.compress(chunk);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut digest = [0u8; 32];
        for (i, word) in self.h.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 implementation (avoids adding external crypto deps).
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::net::TcpListener;

    #[test]
    fn public_dns_preflight_blocks_private_loopback_and_mixed_answers() {
        assert!(
            check_public_dns_with("https://example.net/u", false, |_, port| {
                Ok(vec![SocketAddr::from(([8, 8, 8, 8], port))])
            })
            .is_ok()
        );

        for bad_ip in [
            IpAddr::from([127, 0, 0, 1]),
            IpAddr::from([10, 0, 0, 5]),
            IpAddr::from([169, 254, 169, 254]),
            IpAddr::from([172, 16, 0, 1]),
            IpAddr::from([192, 168, 1, 1]),
            "::1".parse().unwrap(),
            "fe80::1".parse().unwrap(),
        ] {
            assert!(
                check_public_dns_with("https://example.net/u", false, |_, port| {
                    Ok(vec![
                        SocketAddr::from(([8, 8, 8, 8], port)),
                        SocketAddr::new(bad_ip, port),
                    ])
                })
                .is_err(),
                "expected rejection for mixed answer {bad_ip}"
            );
        }
    }

    #[test]
    fn post_one_click_and_dkim_verify_enforce_bounded_streaming_responses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                let payload = "x".repeat(MAX_RESPONSE_BYTES + 256);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });

        let endpoint = format!("http://127.0.0.1:{port}/verify");
        assert!(!verify_signature_loopback(
            &endpoint,
            "example.com",
            "sel1",
            "rsa-sha256",
            "c2ln",
            "00",
            "11",
        ));
        let post_res = post_one_click(&format!("http://127.0.0.1:{port}/unsub"), true, || true);
        assert_eq!(post_res["status"], "uncertain");
        assert_eq!(post_res["issued"], true);
    }

    #[test]
    fn verify_one_click_bytes_accepts_non_utf8_headers_and_relaxed_body() {
        let body = b"Bonjour Ren\xe9  \t monde\r\n\r\n";
        let canon = canonicalize_body(body, "relaxed").unwrap();
        assert_eq!(canon, b"Bonjour Ren\xe9 monde\r\n");
        let bh_b64 = {
            const B64: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let d = sha256_digest(&canon);
            let mut out = String::new();
            for chunk in d.chunks(3) {
                let b0 = chunk[0] as usize;
                let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
                let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
                out.push(B64[b0 >> 2] as char);
                out.push(B64[((b0 & 0x3) << 4) | (b1 >> 4)] as char);
                out.push(if chunk.len() > 1 {
                    B64[((b1 & 0xf) << 2) | (b2 >> 6)] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    B64[b2 & 0x3f] as char
                } else {
                    '='
                });
            }
            out
        };
        let mut raw = Vec::new();
        raw.extend_from_slice(b"From: \"Ren\xe9\" <news@example.com>\r\n");
        raw.extend_from_slice(b"Subject: Caf\xe9\r\n");
        raw.extend_from_slice(b"List-Unsubscribe: <https://example.com/unsub>\r\n");
        raw.extend_from_slice(b"List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n");
        raw.extend_from_slice(
            format!(
                "DKIM-Signature: v=1; a=rsa-sha256; c=relaxed/relaxed; d=example.com;\r\n\ts=sel1; h=from:list-unsubscribe:list-unsubscribe-post;\r\n\tbh={bh_b64}; b=c2ln\r\n\r\n"
            )
            .as_bytes(),
        );
        raw.extend_from_slice(body);

        assert_eq!(
            list::dkim_candidate(&raw).as_deref(),
            Some("https://example.com/unsub")
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_bh_hex = hex_lower(&sha256_digest(&canon));
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains(&expected_bh_hex), "unexpected bh in {req}");
            let reply_body = r#"{"valid":true}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply_body.len(),
                reply_body
            );
            stream.write_all(reply.as_bytes()).unwrap();
        });

        let endpoint = format!("http://127.0.0.1:{port}/verify");
        assert_eq!(
            verify_one_click_bytes(&raw, 1_700_000_000, Some(&endpoint), false),
            Some((
                "https://example.com/unsub".to_owned(),
                "example.com".to_owned()
            ))
        );
        handle.join().unwrap();
    }

    #[test]
    fn execute_unsubscribe_revalidates_cached_mailto_via_safe_uri() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-unsub-mailto-test-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let make_record = |urls: Vec<&str>| SourceRecord {
            account_id: "acc-1".to_owned(),
            email_id: "msg-1".to_owned(),
            account_email: "me@example.com".to_owned(),
            sender: "list@example.com".to_owned(),
            identity: "id-1".to_owned(),
            raw_message: None,
            raw_path: None,
            dkim_verify_endpoint: None,
            now_epoch_secs: None,
            metadata: Some(StoredMetadata {
                version: 1,
                urls: urls.into_iter().map(str::to_owned).collect(),
                one_click: false,
            }),
        };

        for unsafe_mailto in [
            "mailto:unsub@internal.local",
            "mailto:unsub@127.0.0.1",
            "mailto:unsub@example.com?subject=hi%0d%0aBcc:evil@example.com",
            "mailto:unsub@example.com?body=bad%00nul",
            "mailto:unsub@example.com\r\n",
            "mailto:unsub@example.com?cc=evil@example.com",
        ] {
            let rec = make_record(vec![unsafe_mailto]);
            let res = execute_unsubscribe_with_live(
                &dir,
                "acc-1",
                "msg-1",
                true,
                false,
                &mut |_, _| Ok(rec.clone()),
                &mut |_| None,
                &mut |_| Ok(()),
            );
            assert!(
                matches!(res, Err(UnsubscribeError::Unavailable(_))),
                "expected cached unsafe mailto to be rejected: {unsafe_mailto} -> {res:?}"
            );
        }

        // Skips unsafe cached mailto and falls back to the next valid mailto (matching project_action).
        let mixed_mailto = make_record(vec![
            "mailto:bad@host.internal?subject=x%0d%0aBcc:evil@example.com",
            "mailto:leave@EXAMPLE.COM?subject=Stop&body=Now",
        ]);
        let draft = execute_unsubscribe_with_live(
            &dir,
            "acc-1",
            "msg-1",
            true,
            false,
            &mut |_, _| Ok(mixed_mailto.clone()),
            &mut |_| None,
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(draft["status"], "draft");
        assert_eq!(draft["draft"]["to"], "leave@example.com");
        assert_eq!(draft["draft"]["subject"], "Stop");
        assert_eq!(draft["draft"]["text"], "Now");

        // Skips unsafe cached mailto and falls back to valid loopback web URL when allowed.
        let mut opened = Vec::new();
        let fallback_web = make_record(vec!["mailto:bad@127.0.0.1", "http://127.0.0.1:8080/unsub"]);
        let web_res = execute_unsubscribe_with_live(
            &dir,
            "acc-1",
            "msg-1",
            true,
            true,
            &mut |_, _| Ok(fallback_web.clone()),
            &mut |_| None,
            &mut |u| {
                opened.push(u.to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(web_res["status"], "opened");
        assert_eq!(opened, vec!["http://127.0.0.1:8080/unsub"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_one_click_rejects_malformed_x_duplicate_tags_and_invalid_c() {
        let body = b"hello\r\n";
        let bh_b64 = {
            const B64: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let d = sha256_digest(&canonicalize_body(body, "simple").unwrap());
            let mut out = String::new();
            for chunk in d.chunks(3) {
                let b0 = chunk[0] as usize;
                let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
                let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
                out.push(B64[b0 >> 2] as char);
                out.push(B64[((b0 & 0x3) << 4) | (b1 >> 4)] as char);
                out.push(if chunk.len() > 1 {
                    B64[((b1 & 0xf) << 2) | (b2 >> 6)] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    B64[b2 & 0x3f] as char
                } else {
                    '='
                });
            }
            out
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let reply_body = r#"{"valid":true}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply_body.len(),
                    reply_body
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let endpoint = format!("http://127.0.0.1:{port}/verify");

        let build_raw = |dkim_tags: &str| -> Vec<u8> {
            format!(
                "From: list@example.com\r\n\
                 List-Unsubscribe: <https://example.com/unsub>\r\n\
                 List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
                 DKIM-Signature: {dkim_tags}\r\n\r\nhello\r\n"
            )
            .into_bytes()
        };

        let base = format!(
            "v=1; a=rsa-sha256; d=example.com; s=sel1; h=from:list-unsubscribe:list-unsubscribe-post; bh={bh_b64}; b=c2ln"
        );

        // Valid baseline with future x= and valid single/pair c= forms.
        for valid_extra in [
            "x=1800000000; c=simple",
            "x=1800000000; c=relaxed",
            "x=1800000000; c=simple/simple",
            "x=1800000000; c=relaxed/simple",
        ] {
            let raw = build_raw(&format!("{base}; {valid_extra}"));
            assert_eq!(
                verify_one_click_bytes(&raw, 1_700_000_000, Some(&endpoint), false),
                Some((
                    "https://example.com/unsub".to_owned(),
                    "example.com".to_owned()
                )),
                "expected valid DKIM for {valid_extra}"
            );
        }

        // Malformed x=, duplicate tags, and invalid c= must all be rejected.
        for bad_tags in [
            format!("{base}; x=notanumber"),
            format!("{base}; x="),
            format!("{base}; x=-1"),
            format!("{base}; x=+1800000000"),
            format!("{base}; x=99999999999999999999999999999"),
            format!("{base}; x=1; x=bad"),
            format!("{base}; x=1; x=1800000000"),
            format!("{base}; x=1800000000; x=1800000000"),
            format!("{base}; d=evil.com"),
            format!("{base}; c=simple; c=relaxed"),
            format!("{base}; c=bogus"),
            format!("{base}; c=bogus/simple"),
            format!("{base}; c=simple/bogus"),
            format!("{base}; c=relaxed/simple/extra"),
            format!("{base}; c=/simple"),
            format!("{base}; c=relaxed/"),
            format!("{base}; c="),
        ] {
            let raw = build_raw(&bad_tags);
            assert_eq!(
                verify_one_click_bytes(&raw, 1_700_000_000, Some(&endpoint), false),
                None,
                "expected DKIM rejection for: {bad_tags}"
            );
        }
    }

    #[test]
    fn unsubscribe_hardens_base64_alignment_dns_slots_and_web_fallback() {
        assert_eq!(base64_decode("YQ==").as_deref(), Some(b"a".as_slice()));
        assert_eq!(base64_decode("YWJj").as_deref(), Some(b"abc".as_slice()));
        assert_eq!(base64_decode("ab=cd"), None);
        assert_eq!(base64_decode("YQ==="), None);
        assert_eq!(base64_decode("YQ="), None);
        assert_eq!(base64_decode(""), None);

        assert!(domains_aligned("example.com", "example.com"));
        assert!(domains_aligned("mail.example.com", "example.com"));
        assert!(domains_aligned("example.com", "mail.example.com"));
        assert!(!domains_aligned("evil.com", "example.com"));
        assert!(!domains_aligned("notexample.com", "example.com"));
        assert!(!domains_aligned("com", "example.com"));
        assert!(!domains_aligned("evil.co.uk", "bank.co.uk"));

        assert_eq!(
            extract_from_domain(b"From: \"Ren\xe9 <spoof@evil.com>\" <news@example.com>\r\n\r\n")
                .as_deref(),
            Some("example.com")
        );
        assert_eq!(
            extract_from_domain(b"From: a@example.com, b@evil.com\r\n\r\n"),
            None
        );

        let counter = AtomicUsize::new(0);
        assert!(acquire_dns_slot(&counter, 2));
        assert!(acquire_dns_slot(&counter, 2));
        assert!(!acquire_dns_slot(&counter, 2));
        assert_eq!(counter.load(Ordering::Acquire), 2);

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-unsub-web-safe-uri-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let rec = SourceRecord {
            account_id: "acc-1".to_owned(),
            email_id: "msg-1".to_owned(),
            account_email: "me@example.com".to_owned(),
            sender: "list@example.com".to_owned(),
            identity: "id-1".to_owned(),
            raw_message: None,
            raw_path: None,
            dkim_verify_endpoint: None,
            now_epoch_secs: None,
            metadata: Some(StoredMetadata {
                version: 1,
                urls: vec![
                    "https://user:pass@example.com/unsub".to_owned(),
                    "https://example.com:8443/unsub".to_owned(),
                    "https://example.com/unsub#frag".to_owned(),
                    "https://127.0.0.1/unsub".to_owned(),
                ],
                one_click: false,
            }),
        };
        let res = execute_unsubscribe_with_live(
            &dir,
            "acc-1",
            "msg-1",
            true,
            false,
            &mut |_, _| Ok(rec.clone()),
            &mut |_| None,
            &mut |_| panic!("unsafe web URL must not open"),
        )
        .unwrap();
        assert_eq!(res["status"], "error");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_dkim_body_sha256_matches_reference_across_edge_cases_and_rejects_l_tag() {
        let large_55 = "a".repeat(55);
        let large_56 = "b".repeat(56);
        let large_64 = "c".repeat(64);
        let large_multi = format!(
            "  \t leading  \t  spaces \t \r\n\r\n   \t  \r\n{}\t\t{}\r\n{}\r\n\r\n\r\n",
            "x".repeat(130),
            "y".repeat(70),
            "z".repeat(63)
        );
        let cases: Vec<&[u8]> = vec![
            b"",
            b"\r\n",
            b"\r\n\r\n\r\n",
            b"   \t \r\n\t  \r\n\r\n",
            b"hello",
            b"hello\r\n",
            b"hello\r\n\r\n\r\n",
            b"\r\n\r\nhello  \t world   \r\n",
            b"a\r\n\r\n   \t\r\nb\r\n\r\n",
            b"  \t leading  spaces",
            b"Bonjour Ren\xe9  \t monde  \t\r\n\r\n",
            large_55.as_bytes(),
            large_56.as_bytes(),
            large_64.as_bytes(),
            large_multi.as_bytes(),
        ];

        for body in &cases {
            for mode in ["relaxed", "simple"] {
                let reference = sha256_digest(&canonicalize_body(body, mode).unwrap());
                let streamed = canonicalize_body_sha256(body, mode).unwrap();
                assert_eq!(
                    streamed,
                    reference,
                    "digest mismatch for mode={mode}, len={}",
                    body.len()
                );
            }
            // Length-limited prefix slices (e.g. RFC 6376 l= lengths) also stay bit-identical.
            for limit in [0, 1, 5, 16, 55, 56, 64, body.len()] {
                if limit <= body.len() {
                    let slice = &body[..limit];
                    for mode in ["relaxed", "simple"] {
                        let reference = sha256_digest(&canonicalize_body(slice, mode).unwrap());
                        let streamed = canonicalize_body_sha256(slice, mode).unwrap();
                        assert_eq!(
                            streamed, reference,
                            "l={limit} slice mismatch for mode={mode}"
                        );
                    }
                }
            }
        }
        assert_eq!(canonicalize_body_sha256(b"hello\r\n", "bogus"), None);

        // RFC 6376 l= length-limited DKIM signatures remain strictly rejected by verify_one_click_bytes.
        let body = b"hello world\r\n";
        let d = canonicalize_body_sha256(&body[..5], "relaxed").unwrap();
        const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut bh_b64 = String::new();
        for chunk in d.chunks(3) {
            let b0 = chunk[0] as usize;
            let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
            let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
            bh_b64.push(B64[b0 >> 2] as char);
            bh_b64.push(B64[((b0 & 0x3) << 4) | (b1 >> 4)] as char);
            bh_b64.push(if chunk.len() > 1 {
                B64[((b1 & 0xf) << 2) | (b2 >> 6)] as char
            } else {
                '='
            });
            bh_b64.push(if chunk.len() > 2 {
                B64[b2 & 0x3f] as char
            } else {
                '='
            });
        }
        let raw_with_l = format!(
            "From: list@example.com\r\n\
             List-Unsubscribe: <https://example.com/unsub>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             DKIM-Signature: v=1; a=rsa-sha256; c=relaxed/relaxed; d=example.com; s=sel1; \
             l=5; h=from:list-unsubscribe:list-unsubscribe-post; bh={bh_b64}; b=c2ln\r\n\r\n\
             hello world\r\n"
        );
        assert_eq!(
            verify_one_click_bytes(
                raw_with_l.as_bytes(),
                1_700_000_000,
                Some("http://127.0.0.1:9/verify"),
                false
            ),
            None
        );
    }

    fn encode_b64_for_test(bytes: &[u8]) -> String {
        const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as usize;
            let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
            let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
            out.push(B64[b0 >> 2] as char);
            out.push(B64[((b0 & 0x3) << 4) | (b1 >> 4)] as char);
            out.push(if chunk.len() > 1 {
                B64[((b1 & 0xf) << 2) | (b2 >> 6)] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                B64[b2 & 0x3f] as char
            } else {
                '='
            });
        }
        out
    }

    fn spawn_ok_json_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let reply_body = r#"{"valid":true}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply_body.len(),
                    reply_body
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn w17_nested_tokio_runtime_verify_and_post_do_not_panic() {
        let base_url = spawn_ok_json_server();
        let endpoint = format!("{base_url}/verify");
        let unsub_url = format!("{base_url}/unsub");
        let body = b"hello\r\n";
        let bh = encode_b64_for_test(&canonicalize_body_sha256(body, "relaxed").unwrap());
        let raw = format!(
            "From: list@example.com\r\n\
             List-Unsubscribe: <{unsub_url}>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             DKIM-Signature: v=1; a=rsa-sha256; c=relaxed/relaxed; d=example.com; s=sel1; \
             h=from:list-unsubscribe:list-unsubscribe-post; bh={bh}; b=c2ln\r\n\r\nhello\r\n"
        );

        let outer_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        outer_rt.block_on(async {
            let verified =
                verify_one_click_bytes(raw.as_bytes(), 1_700_000_000, Some(&endpoint), true);
            assert_eq!(
                verified,
                Some((unsub_url.clone(), "example.com".to_owned()))
            );
            let posted = post_one_click(&unsub_url, true, || true);
            assert_eq!(posted["status"], "requested");
            assert_eq!(posted["issued"], true);
        });
    }

    #[test]
    fn w17_long_body_line_accepted_and_long_header_line_rejected() {
        let base_url = spawn_ok_json_server();
        let endpoint = format!("{base_url}/verify");
        let long_body = format!("<html>{}</html>\r\n", "a".repeat(MAX_LINE_BYTES + 4096));
        let bh = encode_b64_for_test(
            &canonicalize_body_sha256(long_body.as_bytes(), "relaxed").unwrap(),
        );
        let raw = format!(
            "From: list@example.com\r\n\
             List-Unsubscribe: <https://example.com/unsub>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             DKIM-Signature: v=1; a=rsa-sha256; c=relaxed/relaxed; d=example.com; s=sel1; \
             h=from:list-unsubscribe:list-unsubscribe-post; bh={bh}; b=c2ln\r\n\r\n{long_body}"
        );
        assert_eq!(
            verify_one_click_bytes(raw.as_bytes(), 1_700_000_000, Some(&endpoint), false),
            Some((
                "https://example.com/unsub".to_owned(),
                "example.com".to_owned()
            ))
        );

        // Header line exceeding MAX_LINE_BYTES must still be rejected.
        let long_hdr_raw = format!(
            "From: list@example.com\r\n\
             X-Pad: {}\r\n\
             List-Unsubscribe: <https://example.com/unsub>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             DKIM-Signature: v=1; a=rsa-sha256; c=relaxed/relaxed; d=example.com; s=sel1; \
             h=from:list-unsubscribe:list-unsubscribe-post; bh={bh}; b=c2ln\r\n\r\n{long_body}",
            "p".repeat(MAX_LINE_BYTES + 64)
        );
        assert_eq!(
            verify_one_click_bytes(
                long_hdr_raw.as_bytes(),
                1_700_000_000,
                Some(&endpoint),
                false
            ),
            None
        );
    }

    #[test]
    fn w17_extract_from_domain_blocks_spoofing_trailing_and_group_syntax() {
        for bad in [
            b"From: ceo@bank.com <news@attacker.com>\r\n\r\n".as_slice(),
            b"From: <news@attacker.com> trailing\r\n\r\n".as_slice(),
            b"From: <news@attacker.com> \"trailing\"\r\n\r\n".as_slice(),
            b"From: Group: news@example.com;\r\n\r\n".as_slice(),
            b"From: a\\b <news@example.com>\r\n\r\n".as_slice(),
            b"From: <news@example.com> (unclosed\r\n\r\n".as_slice(),
        ] {
            assert_eq!(
                extract_from_domain(bad),
                None,
                "expected rejection for {:?}",
                String::from_utf8_lossy(bad)
            );
        }

        assert_eq!(
            extract_from_domain(b"From: \"Ren\xe9 <spoof@evil.com>\" <news@example.com>\r\n\r\n")
                .as_deref(),
            Some("example.com")
        );
        assert_eq!(
            extract_from_domain(b"From: Alice (Ops @ HQ) <news@example.com>\r\n\r\n").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            extract_from_domain(b"From: <news@example.com> (Team (HK))\r\n\r\n").as_deref(),
            Some("example.com")
        );
    }

    #[test]
    fn w17_dkim_validates_optional_t_and_i_tags() {
        let base_url = spawn_ok_json_server();
        let endpoint = format!("{base_url}/verify");
        let body = b"hello\r\n";
        let bh = encode_b64_for_test(&canonicalize_body_sha256(body, "simple").unwrap());

        let build_raw = |from: &str, dkim: &str| -> Vec<u8> {
            format!(
                "From: {from}\r\n\
                 List-Unsubscribe: <https://example.com/unsub>\r\n\
                 List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
                 DKIM-Signature: {dkim}\r\n\r\nhello\r\n"
            )
            .into_bytes()
        };

        let base = format!(
            "v=1; a=rsa-sha256; d=example.com; s=sel1; h=from:list-unsubscribe:list-unsubscribe-post; bh={bh}; b=c2ln"
        );

        for good_extra in [
            "t=1699999000; x=1800000000",
            "t=1699999000",
            "i=user@example.com",
            "i=@example.com",
            "i=user@sub.example.com",
            "i=user@ sub.example.com.",
        ] {
            let raw = build_raw("list@example.com", &format!("{base}; {good_extra}"));
            assert_eq!(
                verify_one_click_bytes(&raw, 1_700_000_000, Some(&endpoint), false),
                Some((
                    "https://example.com/unsub".to_owned(),
                    "example.com".to_owned()
                )),
                "expected valid DKIM for {good_extra}"
            );
        }

        for bad_extra in [
            "t=1800000000; x=1750000000",
            "t=1800000000; x=1800000000",
            "t=abc",
            "t=",
            "i=user@other.org",
            "i=user@evil-example.com",
            "i=no-at-sign",
            "i=user@",
            "i=user@..example.com",
        ] {
            let raw = build_raw("list@example.com", &format!("{base}; {bad_extra}"));
            assert_eq!(
                verify_one_click_bytes(&raw, 1_700_000_000, Some(&endpoint), false),
                None,
                "expected DKIM rejection for {bad_extra}"
            );
        }

        // RFC 6376 §6.1.1: i= must be same domain or subdomain of d=, never parent domain.
        let parent_i_raw = build_raw(
            "list@mail.example.com",
            &format!(
                "v=1; a=rsa-sha256; d=mail.example.com; i=user@example.com; s=sel1; \
                 h=from:list-unsubscribe:list-unsubscribe-post; bh={bh}; b=c2ln"
            ),
        );
        assert_eq!(
            verify_one_click_bytes(&parent_i_raw, 1_700_000_000, Some(&endpoint), false),
            None
        );
    }

    #[test]
    fn w17_dns_preflight_pins_all_verified_public_socket_addrs() {
        let ipv4 = IpAddr::from([8, 8, 8, 8]);
        let ipv6: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        let pinned = check_public_dns_with("https://example.net/unsub", false, |_, port| {
            Ok(vec![
                SocketAddr::new(ipv4, port),
                SocketAddr::new(ipv6, port),
            ])
        })
        .unwrap();
        assert_eq!(
            pinned,
            DnsPreflight::Pinned {
                host: "example.net".to_owned(),
                addrs: vec![SocketAddr::new(ipv4, 443), SocketAddr::new(ipv6, 443)],
                is_domain: true,
            }
        );
    }
}
