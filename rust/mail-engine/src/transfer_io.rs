use crate::oauth_google::{load_google_client, select_secret_key, StoredGrantBlob};
use crate::storage::{
    account_by_id, block_on_runtime, folders_for, host_write_priority, resolve_http_client_for_url,
    resolve_runtime_handle, table_columns, table_exists, with_host_mail_db_read,
    with_host_mail_db_write, AccountRecord,
};
use morrow_storage_core::ReadLane;
use crate::transport::{
    encode_imap_wire_mailbox, is_imap_fetch_untagged_start, is_imap_untagged_ok, is_online,
    match_imap_tagged_status, maybe_enable_imap_utf8, parse_fetch_rfc822_size, parse_fetch_uid,
    read_bounded_line_bytes_timeout, read_bounded_line_timeout, refresh_oauth_token_for_transfer,
    TestLoopbackEndpoints, MAX_IMAP_FETCH_HEADER_LINE_BYTES, MAX_IMAP_PROTOCOL_LINE_BYTES,
};
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use morrow_ipc_dispatcher::spoke::SpokeHost;

/// Request parameters for downloading an original RFC822 message for Local Folders archiving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferFetchRequest {
    pub account_id: String,
    pub folder_path: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: Option<String>,
    pub max_bytes: usize,
}

/// Error returned when downloading an original server message for Local Folders archiving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferFetchError {
    Offline,
    Failed { code: &'static str, message: String },
}

/// Request parameters for removing a server source after verified Local Folders archival.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRemoveRequest {
    pub account_id: String,
    pub email_id: String,
    pub folder_path: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: Option<String>,
    pub rfc_message_id: Option<String>,
    pub source_key: String,
}

/// Outcome of a remote source removal after verified Local Folders archival.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferRemoveOutcome {
    Removed {
        cache_refresh_pending: bool,
        detail: String,
    },
    NotRemoved {
        detail: String,
    },
    Unknown {
        detail: String,
    },
}
use morrow_mail_client::oauth_flow::{ImapLoginRetry, Provider};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const MAX_HTTP_JSON_BYTES: usize = 2 * 1024 * 1024;
const IMAP_TIMEOUT: Duration = Duration::from_secs(15);
const DNS_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

static TLS_CLIENT_CONFIG: LazyLock<Result<Arc<rustls::ClientConfig>, String>> =
    LazyLock::new(build_tls_client_config);

static TLS_CONNECTOR: LazyLock<Result<tokio_rustls::TlsConnector, String>> =
    LazyLock::new(build_tls_connector);

trait AsyncMailStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncMailStream for T {}

/// Bidirectional synchronous stream for cross-mailbox IMAP transport (plaintext TCP or verified TLS).
pub trait CrossMailboxStream: std::io::Read + std::io::Write + Send {}
impl<T: std::io::Read + std::io::Write + Send> CrossMailboxStream for T {}

/// Parameters for opening a cross-mailbox IMAP transport session via `mail-engine`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossMailboxImapRequest {
    pub account_id: String,
    pub username: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls: bool,
    pub auth_kind: String,
    pub is_dest: bool,
    pub force_oauth_refresh: bool,
}

/// Connected stream and resolved credential for cross-mailbox IMAP copy/move.
pub struct CrossMailboxImapSession {
    pub stream: Box<dyn CrossMailboxStream>,
    pub credential: String,
    pub can_retry_oauth: bool,
}

/// Error returned when establishing a cross-mailbox IMAP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossMailboxImapError {
    pub code: &'static str,
    pub message: String,
}

impl CrossMailboxImapError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn build_tls_client_config() -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "TLS protocol setup failed".to_owned())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn build_tls_connector() -> Result<tokio_rustls::TlsConnector, String> {
    Ok(tokio_rustls::TlsConnector::from(TLS_CLIENT_CONFIG.clone()?))
}

#[cfg(test)]
fn tokio_rt() -> Result<&'static tokio::runtime::Handle, String> {
    crate::storage::shared_fallback_runtime_handle()
}

#[cfg(test)]
fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    crate::storage::shared_fallback_http_client()
}

async fn resolve_mail_host_addrs(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<SocketAddr> =
        tokio::time::timeout(timeout, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| format!("Timed out resolving mail server {host}."))?
            .map_err(|_| format!("Could not resolve mail server {host}."))?
            .collect();
    if addrs.is_empty() {
        return Err(format!("Could not resolve mail server {host}."));
    }
    Ok(addrs)
}

async fn connect_tcp_addrs_async(
    addrs: &[SocketAddr],
    timeout: Duration,
) -> Result<TcpStream, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut timed_out = false;
    for (idx, &addr) in addrs.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break;
        }
        let left = (addrs.len() - idx) as u32;
        let attempt_timeout = (remaining / left).max(Duration::from_secs(2)).min(remaining);
        match tokio::time::timeout(attempt_timeout, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(_)) => continue,
            Err(_) => {
                timed_out = true;
            }
        }
    }
    if timed_out {
        Err("Timed out connecting to mail server.".to_owned())
    } else {
        Err("Could not connect to mail server.".to_owned())
    }
}

fn connect_tcp_addrs_sync(
    addrs: &[SocketAddr],
    timeout: Duration,
) -> Result<std::net::TcpStream, String> {
    let deadline = std::time::Instant::now() + timeout;
    let mut timed_out = false;
    for (idx, &addr) in addrs.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break;
        }
        let left = (addrs.len() - idx) as u32;
        let attempt_timeout = (remaining / left).max(Duration::from_secs(2)).min(remaining);
        match std::net::TcpStream::connect_timeout(&addr, attempt_timeout) {
            Ok(stream) => return Ok(stream),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                timed_out = true;
            }
            Err(_) => continue,
        }
    }
    if timed_out {
        Err("Timed out connecting to mail server.".to_owned())
    } else {
        Err("Could not connect to mail server.".to_owned())
    }
}

async fn connect_mail_stream(
    host: &str,
    port: u16,
    use_tls: bool,
    has_test_port_override: bool,
) -> Result<Box<dyn AsyncMailStream>, String> {
    let addrs = if has_test_port_override {
        vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]
    } else {
        resolve_mail_host_addrs(host, port, DNS_TIMEOUT).await?
    };
    let tcp = connect_tcp_addrs_async(&addrs, CONNECT_TIMEOUT).await?;
    let tls_override = test_tls_override().filter(|(p, _)| *p == port);
    if !use_tls || (has_test_port_override && tls_override.is_none()) {
        return Ok(Box::new(tcp));
    }
    let connector = if let Some((_, test_cfg)) = tls_override {
        tokio_rustls::TlsConnector::from(test_cfg)
    } else {
        TLS_CONNECTOR.clone()?
    };
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| "Invalid mail server hostname.".to_owned())?;
    let tls = tokio::time::timeout(Duration::from_secs(10), connector.connect(server_name, tcp))
        .await
        .map_err(|_| "Mail server TLS handshake timed out.".to_owned())?
        .map_err(|_| "Mail server TLS certificate verification failed.".to_owned())?;
    Ok(Box::new(tls))
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, &'static str> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err("Response exceeded maximum size.");
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| "Failed reading response body.")?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err("Response exceeded maximum size.");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn read_bounded_text(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, &'static str> {
    let bytes = read_bounded_bytes(resp, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn xoauth2_sasl_base64(user: &str, access_token: &str) -> String {
    let raw = format!("user={user}\x01auth=Bearer {access_token}\x01\x01");
    BASE64_STD.encode(raw.as_bytes())
}

fn escape_imap_quoted(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}

fn url_encode_segment(seg: &str) -> String {
    url::form_urlencoded::byte_serialize(seg.as_bytes()).collect()
}

#[derive(Debug, Clone)]
struct SourceSnapshot {
    account: AccountRecord,
    folder_path: String,
    uid: i64,
    uid_validity: i64,
    gmail_id: Option<String>,
}

fn read_source_snapshot(
    db: &Connection,
    account_id: &str,
    folder_path: &str,
    uid: i64,
    uid_validity: i64,
    hint_gmail_id: Option<&str>,
) -> Result<SourceSnapshot, String> {
    let account = account_by_id(db, account_id)
        .ok_or_else(|| "That mailbox is no longer connected.".to_owned())?;
    let mut gmail_id = hint_gmail_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if gmail_id.is_none()
        && account.mail_transport == "gmail_api"
        && table_exists(db, "gmail_aliases")
    {
        gmail_id = db
            .query_row(
                "SELECT provider_id FROM gmail_aliases
                 WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4
                 LIMIT 1",
                params![account_id, folder_path, uid, uid_validity],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
    }
    Ok(SourceSnapshot {
        account,
        folder_path: folder_path.to_owned(),
        uid,
        uid_validity,
        gmail_id,
    })
}

fn verify_source_still_present(
    db: &Connection,
    account_id: &str,
    folder_path: &str,
    uid: i64,
    uid_validity: i64,
    expected_account: &AccountRecord,
) -> Result<(), String> {
    let current =
        account_by_id(db, account_id).ok_or_else(|| "This mailbox was removed.".to_owned())?;
    if current.created_at != expected_account.created_at
        || current.auth_kind != expected_account.auth_kind
        || current.mail_transport != expected_account.mail_transport
    {
        return Err("Mailbox connection changed during transfer.".to_owned());
    }
    let exists: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM messages
             WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4
               AND COALESCE(is_draft, 0) = 0 AND COALESCE(draft_pending, 0) = 0",
            params![account_id, folder_path, uid, uid_validity],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if exists == 0 {
        return Err("The source message changed before transfer completed.".to_owned());
    }
    Ok(())
}

fn resolve_oauth_for_transfer(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    failed_access_token: Option<&str>,
    overrides: &TestLoopbackEndpoints,
) -> Result<(String, StoredGrantBlob), String> {
    let provider = match account.provider() {
        "google" => Provider::Google,
        "microsoft" => Provider::Microsoft,
        _ => return Err("Unsupported OAuth provider.".to_owned()),
    };
    let configured_google = if provider == Provider::Google {
        let cfg = load_google_client(host.profile_dir())
            .ok_or_else(|| "Google Desktop OAuth configuration is unavailable.".to_owned())?;
        Some(cfg)
    } else {
        None
    };
    let cid = configured_google.as_ref().map(|c| c.client_id.as_str());
    let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
    let blob = blob_opt.ok_or_else(|| "Mailbox OAuth credentials are unavailable.".to_owned())?;
    let refreshed = refresh_oauth_token_for_transfer(
        host,
        account,
        &key,
        &blob,
        failed_access_token,
        overrides,
    )
    .map_err(|err| {
        err["value"]["error"]["message"]
            .as_str()
            .unwrap_or("Could not refresh OAuth access token.")
            .to_owned()
    })?;
    Ok((key, refreshed))
}

fn ensure_fresh_oauth_for_transfer(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    overrides: &TestLoopbackEndpoints,
) -> Result<(String, StoredGrantBlob), String> {
    resolve_oauth_for_transfer(host, account, None, overrides)
}

fn gmail_api_base(overrides: &TestLoopbackEndpoints) -> String {
    if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
        format!("http://127.0.0.1:{port}/gmail/v1/users/me")
    } else {
        "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
    }
}

fn decode_gmail_raw(encoded: &str) -> Result<Vec<u8>, String> {
    let compact: String = encoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            other => other,
        })
        .collect();
    let trimmed = compact.trim_end_matches('=');
    let decoded = URL_SAFE_NO_PAD
        .decode(trimmed)
        .map_err(|_| "Gmail returned an invalid raw RFC822 payload.".to_owned())?;
    if decoded.is_empty() {
        return Err("Gmail returned an empty raw message.".to_owned());
    }
    Ok(decoded)
}

fn fetch_gmail_raw(
    host: &mut dyn SpokeHost,
    snap: &SourceSnapshot,
    max_bytes: usize,
    overrides: &TestLoopbackEndpoints,
) -> Result<Vec<u8>, TransferFetchError> {
    let Some(ref gid) = snap.gmail_id else {
        return Err(TransferFetchError::Failed {
            code: "local_copy",
            message: "Gmail message identifier is missing; sync the folder first.".to_owned(),
        });
    };
    let base = gmail_api_base(overrides);
    let url = format!("{base}/messages/{}?format=raw", url_encode_segment(gid));
    let max_json_bytes = (max_bytes / 3).saturating_mul(4).saturating_add(256 * 1024);

    let rt = resolve_runtime_handle(Some(host)).map_err(|msg| TransferFetchError::Failed {
        code: "local_copy",
        message: msg,
    })?;
    let client =
        resolve_http_client_for_url(Some(host), &url).map_err(|msg| TransferFetchError::Failed {
            code: "local_copy",
            message: msg,
        })?;
    let mut retry = ImapLoginRetry::default();
    let mut failed_oauth_token: Option<String> = None;
    let body_txt = loop {
        let (_key, blob) = resolve_oauth_for_transfer(
            host,
            &snap.account,
            failed_oauth_token.as_deref(),
            overrides,
        )
        .map_err(|msg| TransferFetchError::Failed {
            code: "auth",
            message: msg,
        })?;
        let can_renew = !blob.refresh_token.trim().is_empty();
        let outcome = block_on_runtime(&rt, async {
            let resp = client
                .get(&url)
                .timeout(Duration::from_secs(30))
                .bearer_auth(&blob.access_token)
                .send()
                .await
                .map_err(|_| {
                    (
                        None,
                        "Could not download the original message from Gmail.".to_owned(),
                    )
                })?;
            let status = resp.status();
            if status.as_u16() == 401 {
                return Err((Some(401u16), "Gmail download failed (HTTP 401).".to_owned()));
            }
            if !status.is_success() {
                return Err((
                    Some(status.as_u16()),
                    format!("Gmail download failed (HTTP {}).", status.as_u16()),
                ));
            }
            read_bounded_text(resp, max_json_bytes)
                .await
                .map_err(|msg| (None, msg.to_owned()))
        });
        match outcome {
            Ok(txt) => break txt,
            Err((Some(401), _)) if retry.on_login_rejected(can_renew) => {
                failed_oauth_token = Some(blob.access_token);
            }
            Err((_, msg)) => {
                return Err(TransferFetchError::Failed {
                    code: "local_copy",
                    message: msg,
                });
            }
        }
    };

    let parsed: Value =
        serde_json::from_str(&body_txt).map_err(|_| TransferFetchError::Failed {
            code: "local_copy",
            message: "Gmail returned invalid message JSON.".to_owned(),
        })?;
    let raw_str = parsed["raw"]
        .as_str()
        .ok_or_else(|| TransferFetchError::Failed {
            code: "local_copy",
            message: "Gmail did not include the original raw MIME message.".to_owned(),
        })?;
    let raw_bytes = decode_gmail_raw(raw_str).map_err(|msg| TransferFetchError::Failed {
        code: "local_copy",
        message: msg,
    })?;
    if raw_bytes.len() > max_bytes {
        return Err(TransferFetchError::Failed {
            code: "local_copy",
            message: "This original message exceeds the maximum transfer size.".to_owned(),
        });
    }
    Ok(raw_bytes)
}

async fn authenticate_imap_session<R: AsyncBufReadExt + Unpin, W: AsyncWriteExt + Unpin>(
    reader: &mut R,
    wr: &mut W,
    auth_cmd: &str,
) -> Result<(bool, String, Vec<String>), String> {
    wr.write_all(auth_cmd.as_bytes())
        .await
        .map_err(|_| "IMAP login failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "IMAP login failed.".to_owned())?;
    let mut lines = Vec::new();
    let mut continuations = 0usize;
    for _ in 0..1024 {
        let Some(line) = read_bounded_line_timeout(
            reader,
            IMAP_TIMEOUT,
            MAX_IMAP_PROTOCOL_LINE_BYTES,
            "IMAP server timed out.",
            "IMAP connection closed unexpectedly.",
            "IMAP authentication line exceeded size limit.",
        )
        .await?
        else {
            return Err("IMAP server closed the connection.".to_owned());
        };
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(ok) = match_imap_tagged_status(trimmed, "A001") {
            return Ok((ok, trimmed.to_owned(), lines));
        }
        if trimmed == "+" || trimmed.starts_with("+ ") {
            continuations += 1;
            if continuations > 4 {
                return Err("IMAP authentication continuation exceeded limit.".to_owned());
            }
            wr.write_all(b"\r\n")
                .await
                .map_err(|_| "IMAP authentication continuation failed.".to_owned())?;
            wr.flush()
                .await
                .map_err(|_| "IMAP authentication continuation failed.".to_owned())?;
            continue;
        }
        lines.push(trimmed.to_owned());
    }
    Err("IMAP response exceeded line limit.".to_owned())
}

async fn read_imap_tagged_lines<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
) -> Result<(bool, String, Vec<String>), String> {
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    for _ in 0..1024 {
        let Some(line) = read_bounded_line_timeout(
            reader,
            IMAP_TIMEOUT,
            MAX_IMAP_PROTOCOL_LINE_BYTES,
            "IMAP server timed out.",
            "IMAP connection closed unexpectedly.",
            "IMAP response exceeded size limit.",
        )
        .await?
        else {
            return Err("IMAP server closed the connection.".to_owned());
        };
        total_bytes = total_bytes.saturating_add(line.len());
        if total_bytes > MAX_HTTP_JSON_BYTES {
            return Err("IMAP response exceeded size limit.".to_owned());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
        if let Some(ok) = match_imap_tagged_status(&trimmed, tag) {
            return Ok((ok, trimmed, lines));
        }
        lines.push(trimmed);
    }
    Err("IMAP response exceeded line limit.".to_owned())
}

fn extract_uidvalidity(lines: &[String]) -> Option<i64> {
    for line in lines {
        let upper = line.to_ascii_uppercase();
        if let Some(idx) = upper.find("[UIDVALIDITY ") {
            let rest = &upper[idx + "[UIDVALIDITY ".len()..];
            if let Some(end) = rest.find(']') {
                if let Ok(val) = rest[..end].trim().parse::<i64>() {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn extract_imap_copyuid(lines: &[String]) -> Option<(i64, i64)> {
    for line in lines {
        let upper = line.to_ascii_uppercase();
        if let Some(idx) = upper.find("[COPYUID ") {
            let rest = &upper[idx + "[COPYUID ".len()..];
            if let Some(end) = rest.find(']') {
                let parts: Vec<&str> = rest[..end].split_whitespace().collect();
                if parts.len() >= 3 {
                    let uv = parts[0].parse::<i64>().ok().filter(|&v| v > 0)?;
                    let first_uid_tok = parts[2].split(',').next().unwrap_or("");
                    let first_uid_num = first_uid_tok
                        .split(':')
                        .next()
                        .unwrap_or("")
                        .parse::<i64>()
                        .ok()
                        .filter(|&v| v > 0)?;
                    return Some((uv, first_uid_num));
                }
            }
        }
    }
    None
}

fn extract_capabilities(lines: &[String]) -> Vec<String> {
    let mut caps = Vec::new();
    for line in lines {
        let upper = line.to_ascii_uppercase();
        if let Some(idx) = upper.find("[CAPABILITY ") {
            let rest = &upper[idx + "[CAPABILITY ".len()..];
            let end = rest.find(']').unwrap_or(rest.len());
            for tok in rest[..end].split_whitespace() {
                caps.push(tok.to_owned());
            }
        } else if let Some(rest) = upper.strip_prefix("* CAPABILITY ") {
            for tok in rest.split_whitespace() {
                caps.push(tok.to_owned());
            }
        }
    }
    caps
}

fn is_transfer_raw_body_literal(upper_prefix: &str) -> bool {
    let trimmed = upper_prefix.trim_end();
    let candidate = if let Some(no_gt) = trimmed.strip_suffix('>') {
        if let Some(lt) = no_gt.rfind('<') {
            let origin = &no_gt[lt + 1..];
            if !origin.is_empty() && origin.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                &no_gt[..lt]
            } else {
                trimmed
            }
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    if let Some(before) = candidate.strip_suffix("BODY[]") {
        return before.is_empty() || matches!(before.as_bytes().last(), Some(b' ' | b'\t' | b'('));
    }
    let last_tok = trimmed
        .rsplit(|c: char| c.is_ascii_whitespace() || c == '(')
        .next()
        .unwrap_or("");
    last_tok == "RFC822"
}

fn parse_imap_fetch_header_tokens(
    header_line: &str,
) -> (Option<i64>, Option<usize>, Option<(usize, bool)>) {
    let upper = header_line.to_ascii_uppercase();
    let uid = parse_fetch_uid(header_line);
    let rfc_size = parse_fetch_rfc822_size(header_line);
    let literal_len = header_line.rfind('{').and_then(|open| {
        let after = &header_line[open + 1..];
        let close = after.find('}')?;
        if !after[close + 1..].trim().is_empty() {
            return None;
        }
        let digits = after[..close].trim_end_matches('+');
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let len = digits.parse::<usize>().ok()?;
            let is_body = is_transfer_raw_body_literal(&upper[..open]);
            Some((len, is_body))
        } else {
            None
        }
    });
    (uid, rfc_size, literal_len)
}

#[derive(Default)]
struct PendingFetchItem {
    uid: Option<i64>,
    rfc_size: Option<usize>,
    body: Option<Vec<u8>>,
}

async fn read_imap_fetch_raw<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
    expected_uid: i64,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut pending: Option<PendingFetchItem> = None;
    let mut verified_body: Option<Vec<u8>> = None;
    let mut non_body_literal_bytes = 0usize;
    let settle_pending = |pending: &mut Option<PendingFetchItem>,
                          verified: &mut Option<Vec<u8>>|
     -> Result<(), String> {
        let Some(item) = pending.take() else {
            return Ok(());
        };
        let Some(body) = item.body else {
            return Ok(());
        };
        if item.uid != Some(expected_uid) {
            return Err("IMAP server returned a mismatched UID.".to_owned());
        }
        if let Some(sz) = item.rfc_size {
            if sz != body.len() {
                return Err("IMAP message length did not match RFC822.SIZE.".to_owned());
            }
        }
        if verified.is_some() {
            return Err("IMAP server returned duplicate message bodies.".to_owned());
        }
        *verified = Some(body);
        Ok(())
    };
    for _ in 0..1024 {
        let mut line_buf = Vec::new();
        if !read_bounded_line_bytes_timeout(
            reader,
            &mut line_buf,
            IMAP_TIMEOUT,
            MAX_IMAP_FETCH_HEADER_LINE_BYTES,
            "IMAP server timed out reading message.",
            "IMAP connection dropped while reading message.",
            "IMAP FETCH response exceeded line size limit.",
        )
        .await?
        {
            return Err("IMAP server closed the connection before finishing FETCH.".to_owned());
        }
        let line = String::from_utf8_lossy(&line_buf);
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(ok) = match_imap_tagged_status(trimmed, tag) {
            if !ok {
                return Err("IMAP server rejected message download.".to_owned());
            }
            settle_pending(&mut pending, &mut verified_body)?;
            return verified_body
                .filter(|b| !b.is_empty())
                .ok_or_else(|| "IMAP server did not return raw message bytes.".to_owned());
        }
        if trimmed.trim_start().starts_with('*') {
            settle_pending(&mut pending, &mut verified_body)?;
            pending = is_imap_fetch_untagged_start(trimmed).then(PendingFetchItem::default);
        }
        if let Some(ref mut item) = pending {
            let (uid, rfc_size, literal) = parse_imap_fetch_header_tokens(trimmed);
            if let Some(got_uid) = uid {
                if item.uid.is_some_and(|prev| prev != got_uid)
                    || (item.body.is_some() && got_uid != expected_uid)
                {
                    return Err("IMAP server returned a mismatched UID.".to_owned());
                }
                item.uid = Some(got_uid);
            }
            if let Some(sz) = rfc_size {
                if item.rfc_size.is_some_and(|prev| prev != sz)
                    || item.body.as_ref().is_some_and(|b| b.len() != sz)
                {
                    return Err("IMAP message length did not match RFC822.SIZE.".to_owned());
                }
                item.rfc_size = Some(sz);
            }
            if let Some((len, is_body)) = literal {
                if is_body {
                    if item.uid.is_some_and(|u| u != expected_uid) {
                        return Err("IMAP server returned a mismatched UID.".to_owned());
                    }
                    if item.body.is_some() {
                        return Err("IMAP server returned duplicate message bodies.".to_owned());
                    }
                    if len == 0 || len > max_bytes {
                        return Err(
                            "IMAP message size is empty or exceeds the maximum transfer limit."
                                .to_owned(),
                        );
                    }
                    if let Some(sz) = item.rfc_size {
                        if sz != len {
                            return Err("IMAP message length did not match RFC822.SIZE.".to_owned());
                        }
                    }
                } else if non_body_literal_bytes.saturating_add(len) > max_bytes {
                    return Err(
                        "IMAP message size is empty or exceeds the maximum transfer limit."
                            .to_owned(),
                    );
                }
                let mut raw = vec![0u8; len];
                tokio::time::timeout(Duration::from_secs(30), reader.read_exact(&mut raw))
                    .await
                    .map_err(|_| "IMAP message download timed out.".to_owned())?
                    .map_err(|_| "IMAP message download was truncated.".to_owned())?;
                if is_body {
                    item.body = Some(raw);
                } else {
                    non_body_literal_bytes = non_body_literal_bytes.saturating_add(len);
                }
            }
        }
    }
    Err("IMAP FETCH response exceeded line limit.".to_owned())
}

fn build_imap_auth_command(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    failed_access_token: Option<&str>,
    overrides: &TestLoopbackEndpoints,
) -> Result<(String, Option<String>), String> {
    if account.auth_kind == "oauth2" {
        let (_key, blob) =
            resolve_oauth_for_transfer(host, account, failed_access_token, overrides)?;
        if account.username.contains(['\r', '\n']) || blob.access_token.contains(['\r', '\n']) {
            return Err("Credentials contain unsupported line breaks.".to_owned());
        }
        let xoauth2 = xoauth2_sasl_base64(&account.username, &blob.access_token);
        let used_token = (!blob.refresh_token.is_empty()).then(|| blob.access_token.clone());
        Ok((
            format!("A001 AUTHENTICATE XOAUTH2 {xoauth2}\r\n"),
            used_token,
        ))
    } else {
        let pw = host
            .read_secret(&account.id)
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Mailbox password unavailable.".to_owned())?;
        if account.username.contains(['\r', '\n']) || pw.contains(['\r', '\n']) {
            return Err("Credentials contain unsupported line breaks.".to_owned());
        }
        Ok((
            format!(
                "A001 LOGIN \"{}\" \"{}\"\r\n",
                escape_imap_quoted(&account.username),
                escape_imap_quoted(&pw)
            ),
            None,
        ))
    }
}

fn fetch_imap_raw(
    host: &mut dyn SpokeHost,
    snap: &SourceSnapshot,
    max_bytes: usize,
    overrides: &TestLoopbackEndpoints,
) -> Result<Vec<u8>, TransferFetchError> {
    if snap.folder_path.contains(['\r', '\n', '\0']) {
        return Err(TransferFetchError::Failed {
            code: "local_copy",
            message: "Source folder path contains unsupported line breaks.".to_owned(),
        });
    }
    let has_test_port_override = overrides.imap_port.is_some();
    let port = overrides.imap_port.unwrap_or(snap.account.imap_port);
    let mut retry = ImapLoginRetry::default();
    let mut failed_oauth_token: Option<String> = None;

    loop {
        let (auth_cmd, used_oauth_token) = build_imap_auth_command(
            host,
            &snap.account,
            failed_oauth_token.as_deref(),
            overrides,
        )
        .map_err(|msg| TransferFetchError::Failed {
            code: "auth",
            message: msg,
        })?;
        let can_renew = used_oauth_token.is_some();

        let rt = resolve_runtime_handle(Some(host)).map_err(|msg| TransferFetchError::Failed {
            code: "local_copy",
            message: msg,
        })?;
        let res: Result<Vec<u8>, (&'static str, String)> = block_on_runtime(&rt, async {
            let stream = connect_mail_stream(
                &snap.account.imap_host,
                port,
                snap.account.imap_tls,
                has_test_port_override,
            )
            .await
            .map_err(|e| ("connect", e))?;
            let (rd, mut wr) = tokio::io::split(stream);
            let mut reader = BufReader::new(rd);

            let greeting = read_bounded_line_timeout(
                &mut reader,
                IMAP_TIMEOUT,
                MAX_IMAP_PROTOCOL_LINE_BYTES,
                "IMAP greeting timed out.",
                "IMAP greeting failed.",
                "IMAP greeting exceeded size limit.",
            )
            .await
            .map_err(|msg| ("greet", msg))?
            .ok_or_else(|| ("greet", "IMAP greeting failed.".to_owned()))?;
            if !is_imap_untagged_ok(&greeting) {
                return Err(("greet", "IMAP greeting failed.".to_owned()));
            }
            let mut caps = extract_capabilities(&[greeting]);

            let (auth_ok, auth_line, auth_lines) =
                authenticate_imap_session(&mut reader, &mut wr, &auth_cmd)
                    .await
                    .map_err(|e| ("fetch", e))?;
            if !auth_ok {
                return Err(("auth", "IMAP authentication rejected.".to_owned()));
            }
            caps.extend(extract_capabilities(&[auth_line]));
            caps.extend(extract_capabilities(&auth_lines));

            let mut tag_num = 2usize;
            let utf8_accept =
                maybe_enable_imap_utf8(&mut reader, &mut wr, &caps, &mut tag_num).await;
            let select_tag = format!("A{tag_num:03}");
            tag_num += 1;
            let wire_folder = encode_imap_wire_mailbox(&snap.folder_path, utf8_accept);
            let select_cmd = format!(
                "{select_tag} SELECT \"{}\"\r\n",
                escape_imap_quoted(&wire_folder)
            );
            wr.write_all(select_cmd.as_bytes())
                .await
                .map_err(|_| ("select", "IMAP SELECT failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("select", "IMAP SELECT failed.".to_owned()))?;
            let (select_ok, _, select_lines) = read_imap_tagged_lines(&mut reader, &select_tag)
                .await
                .map_err(|e| ("select", e))?;
            if !select_ok {
                return Err(("select", "IMAP could not select source folder.".to_owned()));
            }
            if snap.uid_validity > 0 {
                if let Some(got_uv) = extract_uidvalidity(&select_lines) {
                    if got_uv != snap.uid_validity {
                        return Err((
                            "uidvalidity",
                            "Mailbox UIDVALIDITY changed; refresh before transferring.".to_owned(),
                        ));
                    }
                }
            }

            let fetch_tag = format!("A{tag_num:03}");
            tag_num += 1;
            let fetch_cmd = format!(
                "{fetch_tag} UID FETCH {} (UID RFC822.SIZE BODY.PEEK[])\r\n",
                snap.uid
            );
            wr.write_all(fetch_cmd.as_bytes())
                .await
                .map_err(|_| ("fetch", "IMAP FETCH failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("fetch", "IMAP FETCH failed.".to_owned()))?;
            let raw = read_imap_fetch_raw(&mut reader, &fetch_tag, snap.uid, max_bytes)
                .await
                .map_err(|e| ("fetch", e))?;
            let logout_tag = format!("A{tag_num:03}");
            let _ = wr
                .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                .await;
            let _ = wr.flush().await;
            Ok(raw)
        });

        match res {
            Ok(raw) => return Ok(raw),
            Err(("auth", _)) if retry.on_login_rejected(can_renew) => {
                failed_oauth_token = used_oauth_token;
            }
            Err((_, msg)) => {
                return Err(TransferFetchError::Failed {
                    code: "local_copy",
                    message: msg,
                });
            }
        }
    }
}

/// Downloads the full original RFC822 MIME message for `mail:transferToLocal` when online.
/// Never holds a SQLite handle across network I/O.
pub fn fetch_source_raw(
    host: &mut dyn SpokeHost,
    req: &TransferFetchRequest,
) -> Result<Vec<u8>, TransferFetchError> {
    if !is_online() {
        return Err(TransferFetchError::Offline);
    }
    let overrides = active_loopback_overrides();
    let snap = with_host_mail_db_read(host, ReadLane::Pooled, |db| {
        let s = read_source_snapshot(
            db,
            &req.account_id,
            &req.folder_path,
            req.uid,
            req.uid_validity,
            req.gmail_id.as_deref(),
        )
        .map_err(|msg| json!(msg))?;
        verify_source_still_present(
            db,
            &req.account_id,
            &req.folder_path,
            req.uid,
            req.uid_validity,
            &s.account,
        )
        .map_err(|msg| json!(msg))?;
        Ok(s)
    })
    .map_err(|err| {
        if let Some(msg) = err.as_str() {
            TransferFetchError::Failed {
                code: "email-gone",
                message: msg.to_owned(),
            }
        } else {
            TransferFetchError::Failed {
                code: "local_copy",
                message: "Local mail is still opening.".to_owned(),
            }
        }
    })?;

    let raw = if snap.account.mail_transport == "gmail_api" {
        fetch_gmail_raw(host, &snap, req.max_bytes, &overrides)?
    } else {
        fetch_imap_raw(host, &snap, req.max_bytes, &overrides)?
    };

    with_host_mail_db_read(host, ReadLane::Pooled, |db| {
        verify_source_still_present(
            db,
            &req.account_id,
            &req.folder_path,
            req.uid,
            req.uid_validity,
            &snap.account,
        )
        .map_err(|msg| json!(msg))
    })
    .map_err(|err| {
        if let Some(msg) = err.as_str() {
            TransferFetchError::Failed {
                code: "email-gone",
                message: msg.to_owned(),
            }
        } else {
            TransferFetchError::Failed {
                code: "local_copy",
                message: "Local mail is still opening.".to_owned(),
            }
        }
    })?;

    Ok(raw)
}

fn is_gmail_non_removable_folder(
    folder_path: &str,
    well_known: Option<&str>,
    provider_id: Option<&str>,
) -> bool {
    let wk = well_known.map(|w| w.trim().to_ascii_lowercase());
    if matches!(
        wk.as_deref(),
        Some(
            "all"
                | "deleteditems"
                | "trash"
                | "junkemail"
                | "spam"
                | "sentitems"
                | "sent"
                | "drafts"
        )
    ) {
        return true;
    }
    if matches!(
        provider_id.map(str::trim),
        Some("__gmail_all__" | "TRASH" | "SPAM" | "SENT" | "DRAFT")
    ) {
        return true;
    }
    let lower = folder_path.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "[gmail]/all mail"
            | "[google mail]/all mail"
            | "[gmail]/trash"
            | "[google mail]/trash"
            | "[gmail]/bin"
            | "[google mail]/bin"
            | "[gmail]/spam"
            | "[google mail]/spam"
            | "[gmail]/sent mail"
            | "[google mail]/sent mail"
            | "[gmail]/drafts"
            | "[google mail]/drafts"
            | "sent"
            | "draft"
            | "drafts"
    )
}

enum GmailLabelError {
    Unauthorized,
    Other(String),
}

fn resolve_gmail_source_label_id(
    client: &reqwest::Client,
    rt: &tokio::runtime::Handle,
    base: &str,
    access_token: &str,
    folder_path: &str,
    well_known: Option<&str>,
    provider_id: Option<&str>,
) -> Result<String, GmailLabelError> {
    if is_gmail_non_removable_folder(folder_path, well_known, provider_id) {
        return Err(GmailLabelError::Other(
            "Local copy saved. This Gmail view has no single removable source label (All Mail / Sent / Drafts / Trash / Spam); the Gmail original was preserved without moving to Trash."
                .to_owned(),
        ));
    }
    if let Some(pid) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(pid.to_owned());
    }
    let labels_url = format!("{base}/labels");
    let labels_txt = block_on_runtime(rt, async {
        let resp = client
            .get(&labels_url)
            .timeout(Duration::from_secs(20))
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|_| {
                GmailLabelError::Other(
                    "Local copy saved. Could not look up the source Gmail label; the original was preserved."
                        .to_owned(),
                )
            })?;
        if resp.status().as_u16() == 401 {
            return Err(GmailLabelError::Unauthorized);
        }
        if !resp.status().is_success() {
            return Err(GmailLabelError::Other(
                "Local copy saved. Gmail label lookup failed; the original was preserved."
                    .to_owned(),
            ));
        }
        read_bounded_text(resp, MAX_HTTP_JSON_BYTES)
            .await
            .map_err(|_| {
                GmailLabelError::Other(
                    "Local copy saved. Gmail label response exceeded limit; the original was preserved."
                        .to_owned(),
                )
            })
    })?;
    let parsed: Value = serde_json::from_str(&labels_txt).unwrap_or(Value::Null);
    if let Some(arr) = parsed["labels"].as_array() {
        for item in arr {
            let name = item["name"].as_str().unwrap_or("");
            let id = item["id"].as_str().unwrap_or("");
            if !id.is_empty()
                && !matches!(id, "TRASH" | "SPAM" | "SENT" | "DRAFT")
                && (name == folder_path || id == folder_path)
            {
                return Ok(id.to_owned());
            }
        }
    }
    Err(GmailLabelError::Other(
        "Local copy saved. No removable Gmail label ID was found for the source folder; the Gmail original was preserved without moving to Trash."
            .to_owned(),
    ))
}

fn recompute_folder_counts(
    tx: &rusqlite::Transaction<'_>,
    account_id: &str,
    folder_paths: &[&str],
) -> bool {
    if !table_exists(tx, "folders") || !table_exists(tx, "messages") {
        return true;
    }
    let fcols = table_columns(tx, "folders");
    let has_total = fcols.contains("total");
    let has_unread = fcols.contains("unread");
    if !has_total && !has_unread {
        return true;
    }
    let mcols = table_columns(tx, "messages");
    let unread_expr = if mcols.contains("unread") {
        "COALESCE(SUM(CASE WHEN unread = 1 THEN 1 ELSE 0 END), 0)"
    } else {
        "0"
    };
    let count_sql = format!(
        "SELECT COUNT(*), {unread_expr} FROM messages WHERE account_id = ?1 AND folder_path = ?2"
    );
    let mut seen = std::collections::HashSet::new();
    for &fp in folder_paths {
        if !seen.insert(fp) {
            continue;
        }
        let Ok((total, unread)) = tx.query_row(&count_sql, params![account_id, fp], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        }) else {
            return false;
        };
        let res = match (has_total, has_unread) {
            (true, true) => tx.execute(
                "UPDATE folders SET total = ?1, unread = ?2 WHERE account_id = ?3 AND path = ?4",
                params![total, unread, account_id, fp],
            ),
            (true, false) => tx.execute(
                "UPDATE folders SET total = ?1 WHERE account_id = ?2 AND path = ?3",
                params![total, account_id, fp],
            ),
            (false, true) => tx.execute(
                "UPDATE folders SET unread = ?1 WHERE account_id = ?2 AND path = ?3",
                params![unread, account_id, fp],
            ),
            (false, false) => Ok(0),
        };
        if res.is_err() {
            return false;
        }
    }
    true
}

fn update_local_cache_after_gmail_unlabel(
    host: &dyn SpokeHost,
    account_id: &str,
    email_id: &str,
    folder_path: &str,
    gmail_id: &str,
    removed_label: &str,
) -> bool {
    let account_id = account_id.to_owned();
    let email_id = email_id.to_owned();
    let folder_path = folder_path.to_owned();
    let gmail_id = gmail_id.to_owned();
    let removed_label = removed_label.to_owned();
    let priority = host_write_priority(host, true);
    with_host_mail_db_write(host, priority, move |db| {
        let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
            return Ok(false);
        };
        if tx
            .execute(
                "DELETE FROM messages WHERE id = ?1 AND account_id = ?2 AND folder_path = ?3",
                params![email_id, account_id, folder_path],
            )
            .is_err()
        {
            return Ok(false);
        }
        if table_exists(&tx, "gmail_messages") {
            let existing_labels: Option<String> = tx
                .query_row(
                    "SELECT labels_json FROM gmail_messages WHERE account_id = ?1 AND provider_id = ?2 LIMIT 1",
                    params![account_id, gmail_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            if let Some(raw_labels) = existing_labels {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw_labels) {
                    let filtered: Vec<Value> = arr
                        .into_iter()
                        .filter(|v| v.as_str() != Some(removed_label.as_str()))
                        .collect();
                    if let Ok(updated_json) = serde_json::to_string(&filtered) {
                        if tx
                            .execute(
                                "UPDATE gmail_messages SET labels_json = ?1 WHERE account_id = ?2 AND provider_id = ?3",
                                params![updated_json, account_id, gmail_id],
                            )
                            .is_err()
                        {
                            return Ok(false);
                        }
                    }
                }
            }
        }
        if !recompute_folder_counts(&tx, &account_id, &[folder_path.as_str()]) {
            return Ok(false);
        }
        Ok(tx.commit().is_ok())
    })
    .unwrap_or(false)
}

fn remove_gmail_source_label(
    host: &mut dyn SpokeHost,
    req: &TransferRemoveRequest,
    snap: &SourceSnapshot,
    folder_well_known: Option<&str>,
    folder_provider_id: Option<&str>,
    overrides: &TestLoopbackEndpoints,
) -> TransferRemoveOutcome {
    let Some(ref gid) = snap.gmail_id else {
        return TransferRemoveOutcome::NotRemoved {
            detail: "Local copy saved. Gmail message ID was unavailable; the original was preserved without moving to Trash.".to_owned(),
        };
    };
    let mut retry = ImapLoginRetry::default();
    let (_key, mut blob) = match ensure_fresh_oauth_for_transfer(host, &snap.account, overrides) {
        Ok(pair) => pair,
        Err(msg) => {
            return TransferRemoveOutcome::NotRemoved {
                detail: format!("Local copy saved. {msg}"),
            };
        }
    };
    let base = gmail_api_base(overrides);
    let rt = match resolve_runtime_handle(Some(host)) {
        Ok(rt) => rt,
        Err(msg) => {
            return TransferRemoveOutcome::NotRemoved {
                detail: format!("Local copy saved. {msg}"),
            };
        }
    };
    let client = match resolve_http_client_for_url(Some(host), &base) {
        Ok(c) => c,
        Err(msg) => {
            return TransferRemoveOutcome::NotRemoved {
                detail: format!("Local copy saved. {msg}"),
            };
        }
    };

    let source_label_id = loop {
        match resolve_gmail_source_label_id(
            &client,
            &rt,
            &base,
            &blob.access_token,
            &req.folder_path,
            folder_well_known,
            folder_provider_id,
        ) {
            Ok(lid) => break lid,
            Err(GmailLabelError::Unauthorized)
                if retry.on_login_rejected(!blob.refresh_token.trim().is_empty()) =>
            {
                blob = match resolve_oauth_for_transfer(
                    host,
                    &snap.account,
                    Some(&blob.access_token),
                    overrides,
                ) {
                    Ok((_k, refreshed)) => refreshed,
                    Err(msg) => {
                        return TransferRemoveOutcome::NotRemoved {
                            detail: format!("Local copy saved. {msg}"),
                        };
                    }
                };
            }
            Err(GmailLabelError::Unauthorized) => {
                return TransferRemoveOutcome::NotRemoved {
                    detail: "Local copy saved. Gmail label lookup failed (HTTP 401); the original was preserved."
                        .to_owned(),
                };
            }
            Err(GmailLabelError::Other(detail)) => {
                return TransferRemoveOutcome::NotRemoved { detail };
            }
        }
    };

    let encoded_gid = url_encode_segment(gid);
    let modify_url = format!("{base}/messages/{encoded_gid}/modify");
    let modify_body = json!({ "removeLabelIds": [source_label_id] });

    enum ModifyResult {
        Succeeded,
        Unauthorized,
        RejectedNotIssued(String),
        Ambiguous(String),
    }

    loop {
        // Final re-validation right before sending the source mutation.
        {
            match with_host_mail_db_read(host, ReadLane::Pooled, |db| {
                verify_source_still_present(
                    db,
                    &req.account_id,
                    &req.folder_path,
                    req.uid,
                    req.uid_validity,
                    &snap.account,
                )
                .map_err(|msg| json!(msg))
            }) {
                Ok(()) => {}
                Err(err) => {
                    let detail = err
                        .as_str()
                        .map(|msg| format!("Local copy saved. {msg}"))
                        .unwrap_or_else(|| {
                            "Local copy saved. Local mail database became unavailable before source label removal.".to_owned()
                        });
                    return TransferRemoveOutcome::NotRemoved { detail };
                }
            }
        }

        let mod_outcome = block_on_runtime(&rt, async {
            let resp = match client
                .post(&modify_url)
                .timeout(Duration::from_secs(20))
                .bearer_auth(&blob.access_token)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(modify_body.to_string())
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    if err.is_connect() {
                        return ModifyResult::RejectedNotIssued(
                            "Local copy saved. Could not connect to Gmail to remove the source label; the original was preserved."
                                .to_owned(),
                        );
                    }
                    return ModifyResult::Ambiguous(
                        "Local copy saved, but the Gmail label-removal request outcome is uncertain. Check Gmail before retrying."
                            .to_owned(),
                    );
                }
            };
            let status = resp.status().as_u16();
            if status == 401 {
                return ModifyResult::Unauthorized;
            }
            let body_txt = read_bounded_text(resp, MAX_HTTP_JSON_BYTES).await.unwrap_or_default();
            let body_json: Option<Value> = serde_json::from_str(&body_txt).ok();
            let explicitly_not_issued = body_json
                .as_ref()
                .and_then(|v| v.get("operationIssued").and_then(Value::as_bool))
                == Some(false);
            if (200..300).contains(&status) {
                ModifyResult::Succeeded
            } else if (400..500).contains(&status) && (explicitly_not_issued || status != 429) {
                ModifyResult::RejectedNotIssued(format!(
                    "Local copy saved. Gmail rejected removing the source label (HTTP {status}); the original was preserved."
                ))
            } else {
                ModifyResult::Ambiguous(format!(
                    "Local copy saved, but Gmail label removal returned an uncertain response (HTTP {status}). Check Gmail before retrying."
                ))
            }
        });

        match mod_outcome {
            ModifyResult::Unauthorized
                if retry.on_login_rejected(!blob.refresh_token.trim().is_empty()) =>
            {
                blob = match resolve_oauth_for_transfer(
                    host,
                    &snap.account,
                    Some(&blob.access_token),
                    overrides,
                ) {
                    Ok((_k, refreshed)) => refreshed,
                    Err(msg) => {
                        return TransferRemoveOutcome::NotRemoved {
                            detail: format!("Local copy saved. {msg}"),
                        };
                    }
                };
            }
            ModifyResult::Unauthorized => {
                return TransferRemoveOutcome::NotRemoved {
                    detail: "Local copy saved. Gmail rejected removing the source label (HTTP 401); the original was preserved."
                        .to_owned(),
                };
            }
            ModifyResult::RejectedNotIssued(detail) => {
                return TransferRemoveOutcome::NotRemoved { detail };
            }
            ModifyResult::Ambiguous(detail) => {
                return TransferRemoveOutcome::Unknown { detail };
            }
            ModifyResult::Succeeded => break,
        }
    }

    // Readback confirmation: verify source label was removed and message was NOT moved to Trash.
    let verify_url = format!("{base}/messages/{encoded_gid}?format=metadata");
    let verified = loop {
        let res = block_on_runtime(&rt, async {
            let resp = client
                .get(&verify_url)
                .timeout(Duration::from_secs(20))
                .bearer_auth(&blob.access_token)
                .send()
                .await
                .map_err(|_| false)?;
            if resp.status().as_u16() == 401 {
                return Err(true);
            }
            if !resp.status().is_success() {
                return Err(false);
            }
            let txt = read_bounded_text(resp, MAX_HTTP_JSON_BYTES)
                .await
                .map_err(|_| false)?;
            let val: Value = serde_json::from_str(&txt).map_err(|_| false)?;
            if val.get("id").and_then(Value::as_str) != Some(gid.as_str()) {
                return Err(false);
            }
            let labels: &[Value] = match val.get("labelIds") {
                None | Some(Value::Null) => &[],
                Some(Value::Array(arr)) => arr.as_slice(),
                Some(_) => return Err(false),
            };
            let still_has_source = labels
                .iter()
                .any(|v| v.as_str() == Some(source_label_id.as_str()));
            let was_trashed = labels.iter().any(|v| v.as_str() == Some("TRASH"));
            if still_has_source || was_trashed {
                Err(false)
            } else {
                Ok(())
            }
        });
        match res {
            Ok(()) => break Ok(()),
            Err(true) if retry.on_login_rejected(!blob.refresh_token.trim().is_empty()) => {
                blob = match resolve_oauth_for_transfer(
                    host,
                    &snap.account,
                    Some(&blob.access_token),
                    overrides,
                ) {
                    Ok((_k, refreshed)) => refreshed,
                    Err(_) => break Err(()),
                };
            }
            Err(_) => break Err(()),
        }
    };
    if verified.is_err() {
        return TransferRemoveOutcome::Unknown {
            detail: "Local copy saved, but Gmail label-removal readback could not confirm the source label was cleared. Check Gmail before retrying."
                .to_owned(),
        };
    }

    let cache_ok = update_local_cache_after_gmail_unlabel(
        host,
        &req.account_id,
        &req.email_id,
        &req.folder_path,
        gid,
        &source_label_id,
    );
    TransferRemoveOutcome::Removed {
        cache_refresh_pending: !cache_ok,
        detail: format!(
            "Local copy verified and source Gmail label '{source_label_id}' removed (other labels and All Mail preserved).{}",
            if cache_ok {
                ""
            } else {
                " Local cache refresh is pending."
            }
        ),
    }
}

fn update_local_cache_after_imap_move(
    host: &dyn SpokeHost,
    account_id: &str,
    email_id: &str,
    folder_path: &str,
    trash_path: &str,
    copyuid: Option<(i64, i64)>,
) -> bool {
    let account_id = account_id.to_owned();
    let email_id = email_id.to_owned();
    let folder_path = folder_path.to_owned();
    let trash_path = trash_path.to_owned();
    let priority = host_write_priority(host, true);
    with_host_mail_db_write(host, priority, move |db| {
        let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
            return Ok(false);
        };
        let res = match copyuid {
            Some((new_uid_validity, new_uid)) if new_uid_validity > 0 && new_uid > 0 => tx.execute(
                "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3
                 WHERE id = ?4 AND account_id = ?5 AND folder_path = ?6",
                params![
                    trash_path,
                    new_uid,
                    new_uid_validity,
                    email_id,
                    account_id,
                    folder_path
                ],
            ),
            _ => {
                // Server omitted COPYUID: drop the moved source row instead of retaining
                // stale source uid/uid_validity in Trash, and mark Trash for resync.
                let del_res = tx.execute(
                    "DELETE FROM messages WHERE id = ?1 AND account_id = ?2 AND folder_path = ?3",
                    params![email_id, account_id, folder_path],
                );
                if del_res.is_ok() && table_exists(&tx, "folders") {
                    let fcols = table_columns(&tx, "folders");
                    let mut fsets = Vec::new();
                    if fcols.contains("uid_cursor") {
                        fsets.push("uid_cursor = 0");
                    }
                    if fcols.contains("synced_at") {
                        fsets.push("synced_at = NULL");
                    }
                    if fcols.contains("initial_sync_done") {
                        fsets.push("initial_sync_done = 0");
                    }
                    if !fsets.is_empty() {
                        let resync_sql = format!(
                            "UPDATE folders SET {} WHERE account_id = ?1 AND path = ?2",
                            fsets.join(", ")
                        );
                        if tx
                            .execute(&resync_sql, params![account_id, trash_path])
                            .is_err()
                        {
                            return Ok(false);
                        }
                    }
                }
                del_res
            }
        };
        if res.is_err() {
            return Ok(false);
        }
        if !recompute_folder_counts(&tx, &account_id, &[folder_path.as_str(), trash_path.as_str()])
        {
            return Ok(false);
        }
        Ok(tx.commit().is_ok())
    })
    .unwrap_or(false)
}

fn remove_imap_source(
    host: &mut dyn SpokeHost,
    req: &TransferRemoveRequest,
    snap: &SourceSnapshot,
    trash_path: Option<&str>,
    overrides: &TestLoopbackEndpoints,
) -> TransferRemoveOutcome {
    let Some(trash) = trash_path.filter(|p| !p.is_empty() && *p != req.folder_path) else {
        return TransferRemoveOutcome::NotRemoved {
            detail: "Local copy saved. No separate Trash folder is available; the IMAP original was preserved without EXPUNGE."
                .to_owned(),
        };
    };
    if snap.folder_path.contains(['\r', '\n', '\0']) || trash.contains(['\r', '\n', '\0']) {
        return TransferRemoveOutcome::NotRemoved {
            detail: "Local copy saved. Folder path contains unsupported line breaks; original preserved."
                .to_owned(),
        };
    }

    let has_test_port_override = overrides.imap_port.is_some();
    let port = overrides.imap_port.unwrap_or(snap.account.imap_port);
    let mut retry = ImapLoginRetry::default();
    let mut failed_oauth_token: Option<String> = None;

    enum ImapMoveOutcome {
        Moved { copyuid: Option<(i64, i64)> },
        NotMoved(String),
        Unknown(String),
        RetryAuth(String),
    }

    loop {
        let (auth_cmd, used_oauth_token) = match build_imap_auth_command(
            host,
            &snap.account,
            failed_oauth_token.as_deref(),
            overrides,
        ) {
            Ok(v) => v,
            Err(msg) => {
                return TransferRemoveOutcome::NotRemoved {
                    detail: format!("Local copy saved. {msg}"),
                };
            }
        };
        let can_renew = used_oauth_token.is_some();
        let rt = match resolve_runtime_handle(Some(host)) {
            Ok(rt) => rt,
            Err(msg) => {
                return TransferRemoveOutcome::NotRemoved {
                    detail: format!("Local copy saved. {msg}"),
                };
            }
        };

        let outcome = block_on_runtime(&rt, async {
            let stream = match connect_mail_stream(
                &snap.account.imap_host,
                port,
                snap.account.imap_tls,
                has_test_port_override,
            )
            .await
            {
                Ok(s) => s,
                Err(e) => return ImapMoveOutcome::NotMoved(format!("Local copy saved. {e}")),
            };
            let (rd, mut wr) = tokio::io::split(stream);
            let mut reader = BufReader::new(rd);

            let Ok(Some(greeting)) = read_bounded_line_timeout(
                &mut reader,
                IMAP_TIMEOUT,
                MAX_IMAP_PROTOCOL_LINE_BYTES,
                "IMAP greeting timed out.",
                "IMAP greeting failed.",
                "IMAP greeting exceeded size limit.",
            )
            .await
            else {
                return ImapMoveOutcome::NotMoved(
                    "Local copy saved. IMAP greeting failed.".to_owned(),
                );
            };
            if !is_imap_untagged_ok(&greeting) {
                return ImapMoveOutcome::NotMoved(
                    "Local copy saved. IMAP greeting failed.".to_owned(),
                );
            }
            let mut caps = extract_capabilities(&[greeting]);

            let Ok((auth_ok, auth_line, auth_lines)) =
                authenticate_imap_session(&mut reader, &mut wr, &auth_cmd).await
            else {
                return ImapMoveOutcome::NotMoved(
                    "Local copy saved. IMAP login failed before sending MOVE.".to_owned(),
                );
            };
            if !auth_ok {
                return ImapMoveOutcome::RetryAuth(
                    "IMAP authentication rejected.".to_owned(),
                );
            }
            caps.extend(extract_capabilities(&[auth_line]));
            caps.extend(extract_capabilities(&auth_lines));

            let mut tag_num = 2usize;
            let utf8_accept =
                maybe_enable_imap_utf8(&mut reader, &mut wr, &caps, &mut tag_num).await;

            if !caps.iter().any(|c| c == "MOVE") {
                let cap_tag = format!("A{tag_num:03}");
                tag_num += 1;
                if wr
                    .write_all(format!("{cap_tag} CAPABILITY\r\n").as_bytes())
                    .await
                    .is_err()
                    || wr.flush().await.is_err()
                {
                    return ImapMoveOutcome::NotMoved(
                        "Local copy saved. Could not check IMAP CAPABILITY; original preserved."
                            .to_owned(),
                    );
                }
                if let Ok((cap_ok, cap_line, cap_lines)) =
                    read_imap_tagged_lines(&mut reader, &cap_tag).await
                {
                    if cap_ok {
                        caps.extend(extract_capabilities(&[cap_line]));
                        caps.extend(extract_capabilities(&cap_lines));
                    }
                }
            }
            if !caps.iter().any(|c| c == "MOVE") {
                let logout_tag = format!("A{tag_num:03}");
                let _ = wr
                    .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                    .await;
                let _ = wr.flush().await;
                return ImapMoveOutcome::NotMoved(
                    "Local copy saved. IMAP server does not support RFC 6851 MOVE; original preserved without EXPUNGE."
                        .to_owned(),
                );
            }

            let select_tag = format!("A{tag_num:03}");
            tag_num += 1;
            let wire_src = encode_imap_wire_mailbox(&snap.folder_path, utf8_accept);
            let select_cmd = format!(
                "{select_tag} SELECT \"{}\"\r\n",
                escape_imap_quoted(&wire_src)
            );
            if wr.write_all(select_cmd.as_bytes()).await.is_err() || wr.flush().await.is_err() {
                return ImapMoveOutcome::NotMoved(
                    "Local copy saved. IMAP SELECT failed before MOVE.".to_owned(),
                );
            }
            let Ok((select_ok, _, select_lines)) =
                read_imap_tagged_lines(&mut reader, &select_tag).await
            else {
                return ImapMoveOutcome::NotMoved(
                    "Local copy saved. IMAP SELECT failed before MOVE.".to_owned(),
                );
            };
            if !select_ok {
                return ImapMoveOutcome::NotMoved(
                    "Local copy saved. Source folder could not be selected.".to_owned(),
                );
            }
            if snap.uid_validity > 0 {
                if let Some(got_uv) = extract_uidvalidity(&select_lines) {
                    if got_uv != snap.uid_validity {
                        return ImapMoveOutcome::NotMoved(
                            "Local copy saved. Source folder UIDVALIDITY changed; original preserved."
                                .to_owned(),
                        );
                    }
                }
            }

            let move_tag = format!("A{tag_num:03}");
            tag_num += 1;
            let wire_trash = encode_imap_wire_mailbox(trash, utf8_accept);
            let move_cmd = format!(
                "{move_tag} UID MOVE {} \"{}\"\r\n",
                snap.uid,
                escape_imap_quoted(&wire_trash)
            );
            if wr.write_all(move_cmd.as_bytes()).await.is_err() || wr.flush().await.is_err() {
                return ImapMoveOutcome::NotMoved(
                    "Local copy saved. Failed to send IMAP UID MOVE; original preserved."
                        .to_owned(),
                );
            }
            match read_imap_tagged_lines(&mut reader, &move_tag).await {
                Ok((true, ok_line, mut lines)) => {
                    lines.push(ok_line);
                    let copyuid = extract_imap_copyuid(&lines);
                    let logout_tag = format!("A{tag_num:03}");
                    let _ = wr
                        .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                        .await;
                    let _ = wr.flush().await;
                    ImapMoveOutcome::Moved { copyuid }
                }
                Ok((false, _, _)) => {
                    let logout_tag = format!("A{tag_num:03}");
                    let _ = wr
                        .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                        .await;
                    let _ = wr.flush().await;
                    ImapMoveOutcome::NotMoved(
                        "Local copy saved. IMAP server refused UID MOVE; original preserved."
                            .to_owned(),
                    )
                }
                Err(_) => ImapMoveOutcome::Unknown(
                    "Local copy saved, but the IMAP UID MOVE outcome is uncertain after sending. Check the mailbox before retrying."
                        .to_owned(),
                ),
            }
        });

        match outcome {
            ImapMoveOutcome::Moved { copyuid } => {
                let cache_ok = update_local_cache_after_imap_move(
                    host,
                    &req.account_id,
                    &req.email_id,
                    &req.folder_path,
                    trash,
                    copyuid,
                );
                let cache_refresh_pending = !cache_ok || copyuid.is_none();
                return TransferRemoveOutcome::Removed {
                    cache_refresh_pending,
                    detail: format!(
                        "Local copy verified and server original moved to Trash via IMAP UID MOVE.{}",
                        if cache_refresh_pending {
                            " Local cache refresh is pending."
                        } else {
                            ""
                        }
                    ),
                };
            }
            ImapMoveOutcome::RetryAuth(_) if retry.on_login_rejected(can_renew) => {
                failed_oauth_token = used_oauth_token;
            }
            ImapMoveOutcome::RetryAuth(msg) => {
                return TransferRemoveOutcome::NotRemoved {
                    detail: format!("Local copy saved. {msg}"),
                };
            }
            ImapMoveOutcome::NotMoved(detail) => {
                return TransferRemoveOutcome::NotRemoved { detail }
            }
            ImapMoveOutcome::Unknown(detail) => return TransferRemoveOutcome::Unknown { detail },
        }
    }
}

fn read_cross_mailbox_password(host: &dyn SpokeHost, account_id: &str) -> Result<String, String> {
    for key in [account_id.to_owned(), format!("{account_id}:imap")] {
        if let Ok(Some(raw)) = host.read_secret(&key) {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) {
                let has_cred_fields = obj.contains_key("password")
                    || obj.contains_key("accessToken")
                    || obj.contains_key("refreshToken");
                if has_cred_fields {
                    let candidate = obj
                        .get("password")
                        .or_else(|| obj.get("accessToken"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    if let Some(pw) = candidate {
                        return Ok(pw.to_owned());
                    }
                    continue;
                }
            }
            if !raw.is_empty() {
                return Ok(raw);
            }
        }
    }
    Err("Mailbox password or OAuth token is unavailable.".to_owned())
}

#[cfg(not(test))]
fn test_tls_override() -> Option<(u16, Arc<rustls::ClientConfig>)> {
    None
}

#[cfg(test)]
fn test_tls_override() -> Option<(u16, Arc<rustls::ClientConfig>)> {
    tests::TEST_TLS_OVERRIDE.with(|cell| cell.borrow().clone())
}

/// Opens a synchronous TCP or verified `rustls` TLS IMAP stream for `morrow-mailbox-transfer`
/// and resolves the current password or refreshed OAuth2 access token without holding `mail.sqlite`.
pub fn connect_cross_mailbox_imap(
    host: &mut dyn SpokeHost,
    req: &CrossMailboxImapRequest,
) -> Result<CrossMailboxImapSession, CrossMailboxImapError> {
    if !is_online() {
        return Err(CrossMailboxImapError::new(
            "PROVIDER_ERROR",
            "Connect to the internet before transferring messages.",
        ));
    }
    if req.imap_host.contains(['\r', '\n', '\0']) || req.username.contains(['\r', '\n', '\0']) {
        return Err(CrossMailboxImapError::new(
            "auth",
            "Credentials contain unsupported control characters.",
        ));
    }
    let overrides = active_loopback_overrides();
    let override_port = if req.is_dest {
        overrides.dest_imap_port.or(overrides.imap_port)
    } else {
        overrides.imap_port
    };
    let has_test_port_override = override_port.is_some();
    if req.imap_host.trim().is_empty() && !has_test_port_override {
        return Err(CrossMailboxImapError::new(
            "imap_config",
            "IMAP server host is not configured.",
        ));
    }
    let tls_test = test_tls_override();
    let tls_for_port = if let Some(ov_port) = override_port {
        tls_test.filter(|(p, _)| *p == ov_port)
    } else {
        tls_test
    };
    let connect_host = if has_test_port_override {
        "127.0.0.1".to_owned()
    } else {
        req.imap_host.clone()
    };
    let port = if let Some((tls_port, _)) = tls_for_port {
        tls_port
    } else {
        override_port.unwrap_or(req.imap_port)
    };
    if port == 0 {
        return Err(CrossMailboxImapError::new(
            "imap_config",
            "IMAP server port is not configured.",
        ));
    }

    thread_local! {
        static LAST_CROSS_MAILBOX_TOKENS: RefCell<HashMap<String, String>> =
            RefCell::new(HashMap::new());
    }

    let (credential, can_retry_oauth) = if req.auth_kind == "oauth2" {
        let account = with_host_mail_db_read(host, ReadLane::Pooled, |db| {
            account_by_id(db, &req.account_id).ok_or_else(|| json!("not_found"))
        })
        .map_err(|err| {
            if err.as_str() == Some("not_found") {
                CrossMailboxImapError::new("auth", "That mailbox is no longer connected.")
            } else {
                CrossMailboxImapError::new("mail_db", "Local mail is still opening.")
            }
        })?;
        let failed_tok = if req.force_oauth_refresh {
            let prior =
                LAST_CROSS_MAILBOX_TOKENS.with(|cell| cell.borrow_mut().remove(&account.id));
            if prior.is_some() {
                prior
            } else {
                let cfg = load_google_client(host.profile_dir());
                let cid = cfg.as_ref().map(|c| c.client_id.as_str());
                let (_k, current_blob) = select_secret_key(host, &account, "imap", cid);
                Some(
                    current_blob
                        .ok_or_else(|| {
                            CrossMailboxImapError::new(
                                "auth",
                                "Mailbox OAuth credentials are unavailable.",
                            )
                        })?
                        .access_token,
                )
            }
        } else {
            None
        };
        let (_key, blob) =
            resolve_oauth_for_transfer(host, &account, failed_tok.as_deref(), &overrides)
                .map_err(|msg| CrossMailboxImapError::new("auth", msg))?;
        if blob.access_token.contains(['\r', '\n', '\0']) {
            return Err(CrossMailboxImapError::new(
                "auth",
                "Credentials contain unsupported control characters.",
            ));
        }
        if !req.force_oauth_refresh {
            LAST_CROSS_MAILBOX_TOKENS.with(|cell| {
                let mut map = cell.borrow_mut();
                if map.len() >= 32 {
                    map.clear();
                }
                map.insert(account.id.clone(), blob.access_token.clone());
            });
        }
        let can_retry = !req.force_oauth_refresh && !blob.refresh_token.is_empty();
        (blob.access_token, can_retry)
    } else {
        let pw = read_cross_mailbox_password(host, &req.account_id)
            .map_err(|msg| CrossMailboxImapError::new("auth", msg))?;
        if pw.contains(['\r', '\n', '\0']) {
            return Err(CrossMailboxImapError::new(
                "auth",
                "Credentials contain unsupported control characters.",
            ));
        }
        (pw, false)
    };

    let addrs = if has_test_port_override || tls_for_port.is_some() {
        vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]
    } else {
        let rt = resolve_runtime_handle(Some(host))
            .map_err(|msg| CrossMailboxImapError::new("PROVIDER_ERROR", msg))?;
        block_on_runtime(
            &rt,
            resolve_mail_host_addrs(connect_host.as_str(), port, DNS_TIMEOUT),
        )
        .map_err(|_| {
            CrossMailboxImapError::new(
                "PROVIDER_ERROR",
                format!("Could not resolve mail server {}.", req.imap_host),
            )
        })?
    };

    let mut tcp = connect_tcp_addrs_sync(&addrs, CONNECT_TIMEOUT)
        .map_err(|msg| CrossMailboxImapError::new("PROVIDER_ERROR", msg))?;
    let _ = tcp.set_read_timeout(Some(IMAP_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(IMAP_TIMEOUT));

    if !req.imap_tls || (has_test_port_override && tls_for_port.is_none()) {
        return Ok(CrossMailboxImapSession {
            stream: Box::new(tcp),
            credential,
            can_retry_oauth,
        });
    }

    let config = if let Some((_, test_cfg)) = tls_for_port {
        test_cfg
    } else {
        TLS_CLIENT_CONFIG
            .clone()
            .map_err(|msg| CrossMailboxImapError::new("PROVIDER_ERROR", msg))?
    };
    let server_name =
        rustls::pki_types::ServerName::try_from(req.imap_host.clone()).map_err(|_| {
            CrossMailboxImapError::new("PROVIDER_ERROR", "Invalid mail server hostname.")
        })?;
    let mut conn = rustls::ClientConnection::new(config, server_name)
        .map_err(|_| CrossMailboxImapError::new("PROVIDER_ERROR", "TLS handshake setup failed."))?;
    while conn.is_handshaking() {
        if let Err(err) = conn.complete_io(&mut tcp) {
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            let msg = if matches!(
                err.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                "Mail server TLS handshake timed out."
            } else {
                "Mail server TLS certificate verification failed."
            };
            return Err(CrossMailboxImapError::new("PROVIDER_ERROR", msg));
        }
    }

    Ok(CrossMailboxImapSession {
        stream: Box::new(rustls::StreamOwned::new(conn, tcp)),
        credential,
        can_retry_oauth,
    })
}

/// Removes the source message/label on the remote server ONLY after destination verification.
/// - Gmail API: removes ONLY the source Gmail label (`removeLabelIds`), preserving other labels & All Mail,
///   and NEVER falls back to `/trash` when no removable label exists.
/// - IMAP: uses `RFC 6851 UID MOVE` to Trash, and NEVER falls back to `EXPUNGE`.
pub fn remove_transfer_source(
    host: &mut dyn SpokeHost,
    req: &TransferRemoveRequest,
) -> TransferRemoveOutcome {
    if !is_online() {
        return TransferRemoveOutcome::NotRemoved {
            detail: "Local copy saved. The server original could not be moved while offline; check the account and retry explicitly.".to_owned(),
        };
    }
    let overrides = active_loopback_overrides();
    let (snap, well_known, provider_id, trash_path) = {
        let read_res = with_host_mail_db_read(host, ReadLane::Pooled, |db| {
            let s = read_source_snapshot(
                db,
                &req.account_id,
                &req.folder_path,
                req.uid,
                req.uid_validity,
                req.gmail_id.as_deref(),
            )
            .map_err(|_| {
                json!("Local copy saved. That mailbox is no longer connected.")
            })?;
            verify_source_still_present(
                db,
                &req.account_id,
                &req.folder_path,
                req.uid,
                req.uid_validity,
                &s.account,
            )
            .map_err(|msg| json!(format!("Local copy saved. {msg}")))?;
            let folders = folders_for(db, &req.account_id);
            let src_folder = folders.iter().find(|f| f.path == req.folder_path);
            let wk = src_folder.and_then(|f| f.well_known.clone());
            let pid = src_folder.and_then(|f| f.provider_id.clone());
            let trash = folders
                .iter()
                .find(|f| matches!(f.well_known.as_deref(), Some("deleteditems" | "trash")))
                .map(|f| f.path.clone());
            Ok((s, wk, pid, trash))
        });
        match read_res {
            Ok(tuple) => tuple,
            Err(err) => {
                let detail = err.as_str().map(str::to_owned).unwrap_or_else(|| {
                    "Local copy saved. Local mail database is unavailable.".to_owned()
                });
                return TransferRemoveOutcome::NotRemoved { detail };
            }
        }
    };

    if snap.account.mail_transport == "gmail_api" {
        remove_gmail_source_label(
            host,
            req,
            &snap,
            well_known.as_deref(),
            provider_id.as_deref(),
            &overrides,
        )
    } else {
        remove_imap_source(host, req, &snap, trash_path.as_deref(), &overrides)
    }
}

#[cfg(not(test))]
fn active_loopback_overrides() -> TestLoopbackEndpoints {
    TestLoopbackEndpoints::from_env()
}

#[cfg(test)]
fn active_loopback_overrides() -> TestLoopbackEndpoints {
    tests::TEST_LOOPBACK_OVERRIDE.with(|cell| {
        cell.borrow()
            .clone()
            .unwrap_or_else(TestLoopbackEndpoints::from_env)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::{BufRead as _, BufReader as StdBufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    thread_local! {
        pub(super) static TEST_LOOPBACK_OVERRIDE: RefCell<Option<TestLoopbackEndpoints>> =
            const { RefCell::new(None) };
        pub(super) static TEST_TLS_OVERRIDE: RefCell<Option<(u16, Arc<rustls::ClientConfig>)>> =
            const { RefCell::new(None) };
    }

    struct TlsOverrideGuard;
    impl TlsOverrideGuard {
        fn set(port: u16, cfg: Arc<rustls::ClientConfig>) -> Self {
            TEST_TLS_OVERRIDE.with(|cell| {
                *cell.borrow_mut() = Some((port, cfg));
            });
            Self
        }
    }
    impl Drop for TlsOverrideGuard {
        fn drop(&mut self) {
            TEST_TLS_OVERRIDE.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }

    struct LoopbackGuard {
        _guard: crate::test_support::GlobalTestGuard,
    }
    impl LoopbackGuard {
        fn set(val: Value) -> Self {
            let guard = crate::test_support::GlobalTestGuard::acquire();
            let parsed: TestLoopbackEndpoints = serde_json::from_value(val).unwrap();
            TEST_LOOPBACK_OVERRIDE.with(|cell| {
                *cell.borrow_mut() = Some(parsed);
            });
            Self { _guard: guard }
        }
    }
    impl Drop for LoopbackGuard {
        fn drop(&mut self) {
            TEST_LOOPBACK_OVERRIDE.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }

    fn write_test_google_oauth(host: &TestHost) {
        std::fs::write(
            host.dir.join("google-oauth.json"),
            json!({ "installed": { "client_id": "cid-1.apps.googleusercontent.com", "client_secret": "sec-1" } }).to_string(),
        )
        .unwrap();
    }

    struct TestHost {
        dir: PathBuf,
        secrets: HashMap<String, String>,
    }

    impl TestHost {
        fn new(name: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("morrow-transfer-io-{name}-{unique}"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                dir,
                secrets: HashMap::new(),
            }
        }
    }

    impl Drop for TestHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl SpokeHost for TestHost {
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
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets
                .insert(account.to_owned(), secret_json.to_owned());
            Ok(())
        }
        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            Ok(self.secrets.remove(account).is_some())
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
    }

    #[test]
    fn gmail_fetch_raw_and_unlabel_only_preserves_other_labels_and_never_trashes_all_mail() {
        let mut host = TestHost::new("gmail-unlabel");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, is_draft INTEGER, draft_pending INTEGER);
             INSERT INTO accounts VALUES ('g1','u@gmail.com','u@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',1700000000,'oauth2','gmail_api',1);
             INSERT INTO folders VALUES ('g1','INBOX','Inbox','inbox','INBOX'),('g1','Work','Work',NULL,'Label_Work'),('g1','[Gmail]/All Mail','All Mail','all','__gmail_all__');
             INSERT INTO gmail_messages VALUES ('g1','gm-1',10,'[\"INBOX\",\"Label_Work\"]');
             INSERT INTO messages VALUES ('m-inbox','g1','INBOX',10,1,'<m1@example.invalid>','gm-1',0,0),
                                         ('m-all','g1','[Gmail]/All Mail',10,1,'<m1@example.invalid>','gm-1',0,0);",
        )
        .unwrap();
        drop(db);

        write_test_google_oauth(&host);
        host.write_secret(
            "g1",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "googleClientId": "cid-1.apps.googleusercontent.com",
                "accessToken": "tok-1",
                "refreshToken": "rt-1",
                "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let raw_eml = b"From: Alice <alice@example.invalid>\r\nSubject: Gmail Move\r\nMessage-ID: <m1@example.invalid>\r\n\r\nHello\r\n";
        let raw_b64 = URL_SAFE_NO_PAD.encode(raw_eml);
        let trash_called = Arc::new(AtomicBool::new(false));
        let trash_called_srv = Arc::clone(&trash_called);
        let unlabelled = Arc::new(AtomicBool::new(false));
        let unlabelled_srv = Arc::clone(&unlabelled);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                if target.contains("/trash") {
                    trash_called_srv.store(true, Ordering::SeqCst);
                }
                let resp_json = if target == "/gmail/v1/users/me/messages/gm-1?format=raw" {
                    json!({ "id": "gm-1", "raw": raw_b64 }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-1/modify" {
                    let req_val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    assert_eq!(req_val["removeLabelIds"], json!(["INBOX"]));
                    unlabelled_srv.store(true, Ordering::SeqCst);
                    json!({ "id": "gm-1", "labelIds": ["Label_Work"] }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-1?format=metadata" {
                    let labels = if unlabelled_srv.load(Ordering::SeqCst) {
                        json!(["Label_Work"])
                    } else {
                        json!(["INBOX", "Label_Work"])
                    };
                    json!({ "id": "gm-1", "labelIds": labels }).to_string()
                } else {
                    "{}".to_owned()
                };
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        let _loopback = LoopbackGuard::set(json!({ "gmailPort": port, "nowMs": 60_000 }));

        let fetched = fetch_source_raw(
            &mut host,
            &TransferFetchRequest {
                account_id: "g1".into(),
                folder_path: "INBOX".into(),
                uid: 10,
                uid_validity: 1,
                gmail_id: Some("gm-1".into()),
                max_bytes: 35 * 1024 * 1024,
            },
        )
        .unwrap();
        assert_eq!(fetched, raw_eml);

        // Moving from All Mail must NOT default to Trash.
        let all_mail_res = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "g1".into(),
                email_id: "m-all".into(),
                folder_path: "[Gmail]/All Mail".into(),
                uid: 10,
                uid_validity: 1,
                gmail_id: Some("gm-1".into()),
                rfc_message_id: Some("<m1@example.invalid>".into()),
                source_key: "sk-all".into(),
            },
        );
        assert!(matches!(
            all_mail_res,
            TransferRemoveOutcome::NotRemoved { .. }
        ));
        assert!(!trash_called.load(Ordering::SeqCst));

        // Moving from INBOX removes ONLY INBOX label and preserves Label_Work & All Mail.
        let inbox_res = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "g1".into(),
                email_id: "m-inbox".into(),
                folder_path: "INBOX".into(),
                uid: 10,
                uid_validity: 1,
                gmail_id: Some("gm-1".into()),
                rfc_message_id: Some("<m1@example.invalid>".into()),
                source_key: "sk-inbox".into(),
            },
        );
        assert!(
            matches!(
                inbox_res,
                TransferRemoveOutcome::Removed {
                    cache_refresh_pending: false,
                    ..
                }
            ),
            "{inbox_res:?}"
        );
        assert!(!trash_called.load(Ordering::SeqCst));

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let inbox_left: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'm-inbox'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let all_left: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'm-all'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let labels_after: String = db
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_left, 0);
        assert_eq!(all_left, 1);
        assert_eq!(labels_after, "[\"Label_Work\"]");

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }

    #[test]
    fn imap_fetch_raw_and_uid_move_never_falls_back_to_expunge() {
        let mut host = TestHost::new("imap-move");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, is_draft INTEGER, draft_pending INTEGER);
             INSERT INTO accounts VALUES ('imap-1','u@imap.invalid','u@imap.invalid','imap','127.0.0.1',993,0,'127.0.0.1',465,0,'/',1700000000,'password','imap',NULL);
             INSERT INTO folders VALUES ('imap-1','INBOX','Inbox','inbox',NULL),('imap-1','Trash','Trash','deleteditems',NULL);
             INSERT INTO messages VALUES ('m1','imap-1','INBOX',42,99,'<m1@imap.invalid>',NULL,0,0);",
        )
        .unwrap();
        drop(db);
        host.write_secret("imap-1", "secret-pw").unwrap();

        let raw_eml = b"From: Bob <bob@imap.invalid>\r\nSubject: IMAP Raw\r\n\r\nBody\r\n".to_vec();
        let raw_eml_srv = raw_eml.clone();
        let saw_expunge = Arc::new(AtomicBool::new(false));
        let saw_expunge_srv = Arc::clone(&saw_expunge);
        let advertise_move = Arc::new(AtomicBool::new(false));
        let advertise_move_srv = Arc::clone(&advertise_move);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(3, ' ');
                    let tag = parts.next().unwrap_or("A000");
                    let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                    let rest = parts.next().unwrap_or("");
                    if cmd == "EXPUNGE"
                        || (cmd == "UID" && rest.to_ascii_uppercase().contains("EXPUNGE"))
                    {
                        saw_expunge_srv.store(true, Ordering::SeqCst);
                    }
                    match cmd.as_str() {
                        "LOGIN" => {
                            let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                        }
                        "CAPABILITY" => {
                            if advertise_move_srv.load(Ordering::SeqCst) {
                                let _ = s.write_all(b"* CAPABILITY IMAP4rev1 UIDPLUS MOVE\r\n");
                            } else {
                                let _ = s.write_all(b"* CAPABILITY IMAP4rev1 UIDPLUS\r\n");
                            }
                            let _ = s.write_all(format!("{tag} OK CAPABILITY\r\n").as_bytes());
                        }
                        "SELECT" => {
                            let _ = s.write_all(
                                format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 99] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n").as_bytes(),
                            );
                        }
                        "UID" if rest.to_ascii_uppercase().starts_with("FETCH ") => {
                            let hdr = format!(
                                "* 1 FETCH (UID 42 RFC822.SIZE {} BODY[] {{{}}}\r\n",
                                raw_eml_srv.len(),
                                raw_eml_srv.len()
                            );
                            let _ = s.write_all(hdr.as_bytes());
                            let _ = s.write_all(&raw_eml_srv);
                            let _ = s.write_all(format!(")\r\n{tag} OK UID FETCH\r\n").as_bytes());
                        }
                        "UID" if rest.to_ascii_uppercase().starts_with("MOVE 42 ") => {
                            let _ = s.write_all(
                                format!("* OK [COPYUID 200 42 501] Moved\r\n{tag} OK UID MOVE\r\n")
                                    .as_bytes(),
                            );
                        }
                        "LOGOUT" => {
                            let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                            break;
                        }
                        _ => {
                            let _ = s.write_all(format!("{tag} BAD unsupported\r\n").as_bytes());
                        }
                    }
                }
            }
        });

        let _loopback = LoopbackGuard::set(json!({ "imapPort": port }));

        let fetched = fetch_source_raw(
            &mut host,
            &TransferFetchRequest {
                account_id: "imap-1".into(),
                folder_path: "INBOX".into(),
                uid: 42,
                uid_validity: 99,
                gmail_id: None,
                max_bytes: 64 * 1024 * 1024,
            },
        )
        .unwrap();
        assert_eq!(fetched, raw_eml);

        // Without MOVE capability, must refuse removal and never EXPUNGE.
        let no_move = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "imap-1".into(),
                email_id: "m1".into(),
                folder_path: "INBOX".into(),
                uid: 42,
                uid_validity: 99,
                gmail_id: None,
                rfc_message_id: Some("<m1@imap.invalid>".into()),
                source_key: "sk-imap".into(),
            },
        );
        assert!(matches!(no_move, TransferRemoveOutcome::NotRemoved { .. }));
        assert!(!saw_expunge.load(Ordering::SeqCst));

        // With MOVE capability, executes UID MOVE and updates cache.
        advertise_move.store(true, Ordering::SeqCst);
        let moved = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "imap-1".into(),
                email_id: "m1".into(),
                folder_path: "INBOX".into(),
                uid: 42,
                uid_validity: 99,
                gmail_id: None,
                rfc_message_id: Some("<m1@imap.invalid>".into()),
                source_key: "sk-imap".into(),
            },
        );
        assert!(
            matches!(
                moved,
                TransferRemoveOutcome::Removed {
                    cache_refresh_pending: false,
                    ..
                }
            ),
            "{moved:?}"
        );
        assert!(!saw_expunge.load(Ordering::SeqCst));

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (new_folder, new_uid, new_uv): (String, i64, i64) = db
            .query_row(
                "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'm1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((new_folder.as_str(), new_uid, new_uv), ("Trash", 501, 200));

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }

    #[test]
    fn gmail_500_or_readback_mismatch_returns_unknown_without_mutating_cache() {
        let mut host = TestHost::new("gmail-500");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, is_draft INTEGER, draft_pending INTEGER);
             INSERT INTO accounts VALUES ('g1','u@gmail.com','u@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',1700000000,'oauth2','gmail_api',1);
             INSERT INTO folders VALUES ('g1','Work','Work',NULL,'');
             INSERT INTO gmail_messages VALUES ('g1','gm-9',10,'[\"INBOX\",\"Label_Work\"]');
             INSERT INTO messages VALUES ('m-work','g1','Work',10,1,'<m9@example.invalid>','gm-9',0,0);",
        )
        .unwrap();
        drop(db);

        write_test_google_oauth(&host);
        host.write_secret(
            "g1",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "googleClientId": "cid-1.apps.googleusercontent.com",
                "accessToken": "tok-1",
                "refreshToken": "rt-1",
                "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let (status_line, resp_json) = if target == "/gmail/v1/users/me/labels" {
                    (
                        "HTTP/1.1 200 OK",
                        json!({ "labels": [{ "id": "Label_Work", "name": "Work" }] }).to_string(),
                    )
                } else {
                    (
                        "HTTP/1.1 500 Internal Server Error",
                        json!({ "error": { "code": 500 } }).to_string(),
                    )
                };
                let http = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        let _loopback = LoopbackGuard::set(json!({ "gmailPort": port, "nowMs": 60_000 }));

        let res = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "g1".into(),
                email_id: "m-work".into(),
                folder_path: "Work".into(),
                uid: 10,
                uid_validity: 1,
                gmail_id: Some("gm-9".into()),
                rfc_message_id: Some("<m9@example.invalid>".into()),
                source_key: "sk-work".into(),
            },
        );
        assert!(
            matches!(res, TransferRemoveOutcome::Unknown { .. }),
            "{res:?}"
        );

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'm-work'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }

    #[test]
    fn gmail_omitted_label_ids_returns_removed_and_blocks_sent_and_draft() {
        let mut host = TestHost::new("gmail-omitted-labels");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, unread INTEGER NOT NULL DEFAULT 0, is_draft INTEGER, draft_pending INTEGER);
             INSERT INTO accounts VALUES ('g1','u@gmail.com','u@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',1700000000,'oauth2','gmail_api',1);
             INSERT INTO folders VALUES
                ('g1','INBOX','Inbox','inbox','INBOX',1,1),
                ('g1','[Gmail]/Sent Mail','Sent Mail','sentitems','SENT',0,1),
                ('g1','CustomSent','CustomSent',NULL,NULL,0,1),
                ('g1','CustomDraft','CustomDraft',NULL,'DRAFT',0,1);
             INSERT INTO gmail_messages VALUES ('g1','gm-1',10,'[\"INBOX\"]'),('g1','gm-2',11,'[\"SENT\"]'),('g1','gm-3',12,'[\"DRAFT\"]');
             INSERT INTO messages VALUES
                ('m-inbox','g1','INBOX',10,1,'<m1@example.invalid>','gm-1',1,0,0),
                ('m-sent','g1','[Gmail]/Sent Mail',11,1,'<m2@example.invalid>','gm-2',0,0,0),
                ('m-custom-sent','g1','CustomSent',12,1,'<m2b@example.invalid>','gm-2',0,0,0),
                ('m-draft','g1','CustomDraft',13,1,'<m3@example.invalid>','gm-3',0,0,0);",
        )
        .unwrap();
        drop(db);

        write_test_google_oauth(&host);
        host.write_secret(
            "g1",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "googleClientId": "cid-1.apps.googleusercontent.com",
                "accessToken": "tok-1",
                "refreshToken": "rt-1",
                "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let modify_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let modify_calls_srv = Arc::clone(&modify_calls);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let resp_json = if target == "/gmail/v1/users/me/labels" {
                    json!({ "labels": [{ "id": "SENT", "name": "CustomSent" }] }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-1/modify" {
                    modify_calls_srv.fetch_add(1, Ordering::SeqCst);
                    json!({ "id": "gm-1" }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-1?format=metadata" {
                    // Omitted labelIds after removing the sole label.
                    json!({ "id": "gm-1" }).to_string()
                } else {
                    "{}".to_owned()
                };
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        let _loopback = LoopbackGuard::set(json!({ "gmailPort": port, "nowMs": 60_000 }));

        // SENT & DRAFT (by path, well_known, provider_id, and /labels lookup) must be refused without /modify.
        for (email_id, folder_path, uid, gid) in [
            ("m-sent", "[Gmail]/Sent Mail", 11, "gm-2"),
            ("m-custom-sent", "CustomSent", 12, "gm-2"),
            ("m-draft", "CustomDraft", 13, "gm-3"),
        ] {
            let blocked = remove_transfer_source(
                &mut host,
                &TransferRemoveRequest {
                    account_id: "g1".into(),
                    email_id: email_id.into(),
                    folder_path: folder_path.into(),
                    uid,
                    uid_validity: 1,
                    gmail_id: Some(gid.into()),
                    rfc_message_id: None,
                    source_key: format!("sk-{email_id}"),
                },
            );
            assert!(
                matches!(blocked, TransferRemoveOutcome::NotRemoved { .. }),
                "{folder_path}: {blocked:?}"
            );
        }
        assert_eq!(modify_calls.load(Ordering::SeqCst), 0);

        // Removing the sole label (INBOX) with omitted labelIds in metadata readback succeeds.
        let res = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "g1".into(),
                email_id: "m-inbox".into(),
                folder_path: "INBOX".into(),
                uid: 10,
                uid_validity: 1,
                gmail_id: Some("gm-1".into()),
                rfc_message_id: Some("<m1@example.invalid>".into()),
                source_key: "sk-inbox-sole".into(),
            },
        );
        assert!(
            matches!(
                res,
                TransferRemoveOutcome::Removed {
                    cache_refresh_pending: false,
                    ..
                }
            ),
            "{res:?}"
        );
        assert_eq!(modify_calls.load(Ordering::SeqCst), 1);

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let labels_after: String = db
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let (total, unread): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(labels_after, "[]");
        assert_eq!((total, unread), (0, 0));

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }

    #[test]
    fn imap_xoauth2_continuation_retries_oauth_and_rejects_crlf_folder_paths() {
        let mut host = TestHost::new("imap-xoauth2-cont");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, unread INTEGER NOT NULL DEFAULT 0, is_draft INTEGER, draft_pending INTEGER);
             INSERT INTO accounts VALUES ('imap-oa','u@gmail.com','u@gmail.com','gmail','127.0.0.1',993,0,'127.0.0.1',465,0,'/',1700000000,'oauth2','imap',NULL),('imap-bad-trash','u2@imap.invalid','u2@imap.invalid','imap','127.0.0.1',993,0,'127.0.0.1',465,0,'/',1700000000,'password','imap',NULL);
             INSERT INTO folders VALUES ('imap-oa','INBOX','Inbox','inbox',NULL,1,1),('imap-oa','Trash','Trash','deleteditems',NULL,0,0),('imap-oa','Bad\r\nFolder','Bad',NULL,NULL,0,1),('imap-bad-trash','INBOX','Inbox','inbox',NULL,0,1),('imap-bad-trash','Trash\r\nEvil','Trash','deleteditems',NULL,0,0);
             INSERT INTO messages VALUES ('m1','imap-oa','INBOX',42,99,'<m1@imap.invalid>',NULL,1,0,0),('m-crlf','imap-oa','Bad\r\nFolder',43,99,'<m2@imap.invalid>',NULL,0,0,0),('m-bad-trash','imap-bad-trash','INBOX',44,99,'<m3@imap.invalid>',NULL,0,0,0);",
        )
        .unwrap();
        drop(db);

        write_test_google_oauth(&host);
        host.write_secret(
            "imap-oa",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "googleClientId": "cid-1.apps.googleusercontent.com",
                "accessToken": "expired-tok",
                "refreshToken": "rt-1",
                "grantedScopes": "https://mail.google.com/",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_tok = Arc::clone(&stop);
        let tok_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tok_port = tok_listener.local_addr().unwrap().port();
        tok_listener.set_nonblocking(true).unwrap();
        let tok_srv = std::thread::spawn(move || {
            while !stop_tok.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = tok_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                let resp = json!({
                    "access_token": "fresh-tok",
                    "expires_in": 3600
                })
                .to_string();
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.len(),
                    resp
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        let fresh_xoauth2 = xoauth2_sasl_base64("u@gmail.com", "fresh-tok");
        let saw_continuation_ack = Arc::new(AtomicBool::new(false));
        let saw_continuation_ack_srv = Arc::clone(&saw_continuation_ack);
        let stop_imap = Arc::clone(&stop);
        let imap_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 AUTH=XOAUTH2 MOVE] ready\r\n");
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(3, ' ');
                    let tag = parts.next().unwrap_or("A000");
                    let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                    let rest = parts.next().unwrap_or("");
                    match cmd.as_str() {
                        "AUTHENTICATE" => {
                            if rest.ends_with(&fresh_xoauth2) {
                                let _ = s.write_all(format!("{tag} OK AUTH\r\n").as_bytes());
                            } else {
                                // Send RFC 7628 "+ <base64>" error challenge and require client "\r\n" before NO.
                                let _ = s.write_all(b"+ eyJzdGF0dXMiOiI0MDAifQ==\r\n");
                                let mut cont_ack = String::new();
                                if reader.read_line(&mut cont_ack).unwrap_or(0) > 0
                                    && cont_ack == "\r\n"
                                {
                                    saw_continuation_ack_srv.store(true, Ordering::SeqCst);
                                    let _ = s.write_all(
                                        format!("{tag} NO [AUTHENTICATIONFAILED] expired\r\n")
                                            .as_bytes(),
                                    );
                                }
                            }
                        }
                        "SELECT" => {
                            let _ = s.write_all(
                                format!(
                                    "* 1 EXISTS\r\n* OK [UIDVALIDITY 99] ok\r\n{tag} OK SELECT\r\n"
                                )
                                .as_bytes(),
                            );
                        }
                        "UID" if rest.to_ascii_uppercase().starts_with("MOVE 42 ") => {
                            let _ = s.write_all(
                                format!("{tag} OK [COPYUID 201 42 601] UID MOVE\r\n").as_bytes(),
                            );
                        }
                        "LOGOUT" => {
                            let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                            break;
                        }
                        _ => {
                            let _ = s.write_all(format!("{tag} BAD unsupported\r\n").as_bytes());
                        }
                    }
                }
            }
        });

        let _loopback = LoopbackGuard::set(
            json!({ "imapPort": imap_port, "tokenPort": tok_port, "nowMs": 60_000 }),
        );

        // CRLF folder_path must be rejected before sending any IMAP commands.
        let crlf_fetch = fetch_source_raw(
            &mut host,
            &TransferFetchRequest {
                account_id: "imap-oa".into(),
                folder_path: "Bad\r\nFolder".into(),
                uid: 43,
                uid_validity: 99,
                gmail_id: None,
                max_bytes: 1024 * 1024,
            },
        );
        assert!(matches!(crlf_fetch, Err(TransferFetchError::Failed { .. })));

        let crlf_move = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "imap-oa".into(),
                email_id: "m-crlf".into(),
                folder_path: "Bad\r\nFolder".into(),
                uid: 43,
                uid_validity: 99,
                gmail_id: None,
                rfc_message_id: None,
                source_key: "sk-crlf".into(),
            },
        );
        assert!(matches!(
            crlf_move,
            TransferRemoveOutcome::NotRemoved { .. }
        ));

        let crlf_trash_move = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "imap-bad-trash".into(),
                email_id: "m-bad-trash".into(),
                folder_path: "INBOX".into(),
                uid: 44,
                uid_validity: 99,
                gmail_id: None,
                rfc_message_id: None,
                source_key: "sk-bad-trash".into(),
            },
        );
        assert!(matches!(
            crlf_trash_move,
            TransferRemoveOutcome::NotRemoved { .. }
        ));

        // XOAUTH2 "+ <base64>" continuation triggers "\r\n" -> A001 NO -> OAuth refresh -> UID MOVE.
        let moved = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "imap-oa".into(),
                email_id: "m1".into(),
                folder_path: "INBOX".into(),
                uid: 42,
                uid_validity: 99,
                gmail_id: None,
                rfc_message_id: Some("<m1@imap.invalid>".into()),
                source_key: "sk-imap-oa".into(),
            },
        );
        assert!(
            matches!(
                moved,
                TransferRemoveOutcome::Removed {
                    cache_refresh_pending: false,
                    ..
                }
            ),
            "{moved:?}"
        );
        assert!(saw_continuation_ack.load(Ordering::SeqCst));

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let (inbox_total, inbox_unread): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'imap-oa' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (trash_total, trash_unread): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'imap-oa' AND path = 'Trash'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((inbox_total, inbox_unread), (0, 0));
        assert_eq!((trash_total, trash_unread), (1, 1));
        let (moved_folder, moved_uid, moved_uv): (String, i64, i64) = db
            .query_row(
                "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'm1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (moved_folder.as_str(), moved_uid, moved_uv),
            ("Trash", 601, 201)
        );

        stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        tok_srv.join().unwrap();
    }

    const TEST_TLS_CA_DER: &[u8] = &[
        0x30, 0x82, 0x01, 0x82, 0x30, 0x82, 0x01, 0x28, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x3c, 0x4c, 0xae, 0x7a, 0xf4, 0x26, 0xe3, 0xb3, 0xb8, 0xd6, 0x66, 0x21, 0x71, 0x6e, 0x49,
        0x8e, 0x73, 0x6c, 0x1a, 0x5d, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04,
        0x03, 0x02, 0x30, 0x1e, 0x31, 0x1c, 0x30, 0x1a, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x13,
        0x4d, 0x6f, 0x72, 0x72, 0x6f, 0x77, 0x20, 0x54, 0x65, 0x73, 0x74, 0x20, 0x52, 0x6f, 0x6f,
        0x74, 0x20, 0x43, 0x41, 0x30, 0x20, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x30, 0x38, 0x31,
        0x35, 0x31, 0x36, 0x32, 0x31, 0x5a, 0x18, 0x0f, 0x32, 0x30, 0x39, 0x35, 0x30, 0x35, 0x32,
        0x30, 0x31, 0x35, 0x31, 0x36, 0x32, 0x31, 0x5a, 0x30, 0x1e, 0x31, 0x1c, 0x30, 0x1a, 0x06,
        0x03, 0x55, 0x04, 0x03, 0x0c, 0x13, 0x4d, 0x6f, 0x72, 0x72, 0x6f, 0x77, 0x20, 0x54, 0x65,
        0x73, 0x74, 0x20, 0x52, 0x6f, 0x6f, 0x74, 0x20, 0x43, 0x41, 0x30, 0x59, 0x30, 0x13, 0x06,
        0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d,
        0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0xb8, 0x01, 0x4c, 0xed, 0xfc, 0x34, 0x5e, 0xee,
        0x0f, 0x0c, 0xc5, 0xcb, 0x47, 0x7b, 0xa3, 0x38, 0x18, 0xf8, 0xe6, 0x95, 0xf7, 0xe1, 0x58,
        0x03, 0xaf, 0x4f, 0x1b, 0xf6, 0x40, 0xc4, 0xfd, 0x0e, 0xbf, 0xb0, 0x4f, 0x0d, 0x04, 0x3f,
        0x13, 0x79, 0x5d, 0xdd, 0x74, 0xbe, 0x85, 0x09, 0xd5, 0x9a, 0xc1, 0xeb, 0x29, 0xc6, 0xb0,
        0xc5, 0x72, 0xdb, 0x2a, 0xce, 0x7b, 0x9c, 0x79, 0xe2, 0x83, 0x3a, 0xa3, 0x42, 0x30, 0x40,
        0x30, 0x0f, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x05, 0x30, 0x03, 0x01,
        0x01, 0xff, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03,
        0x02, 0x01, 0x06, 0x30, 0x1d, 0x06, 0x03, 0x55, 0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0x66,
        0x66, 0xb3, 0x77, 0xa7, 0x83, 0x34, 0xdb, 0xd2, 0x4d, 0x61, 0x77, 0xb7, 0x61, 0x13, 0x1c,
        0x92, 0x26, 0x74, 0x10, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03,
        0x02, 0x03, 0x48, 0x00, 0x30, 0x45, 0x02, 0x21, 0x00, 0x98, 0x78, 0x82, 0xb8, 0x13, 0xda,
        0x66, 0x06, 0xb9, 0x11, 0x0f, 0xc9, 0x3e, 0x5d, 0x66, 0x5a, 0xac, 0x9b, 0x61, 0x31, 0x52,
        0x9a, 0x9f, 0xf0, 0x14, 0xe4, 0xdd, 0x40, 0xbf, 0x9e, 0x8d, 0xc5, 0x02, 0x20, 0x24, 0x33,
        0x5f, 0x2a, 0x93, 0x05, 0xf6, 0x13, 0x25, 0xa5, 0xc8, 0xb0, 0x67, 0x6a, 0xd5, 0x5f, 0x40,
        0xcd, 0x04, 0x4f, 0x67, 0xe0, 0xf3, 0xa1, 0x42, 0x69, 0xb6, 0xdc, 0x6a, 0xb8, 0xab, 0x40,
    ];
    const TEST_TLS_LEAF_DER: &[u8] = &[
        0x30, 0x82, 0x01, 0xb7, 0x30, 0x82, 0x01, 0x5d, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x34, 0x43, 0x1c, 0x85, 0xfa, 0xa8, 0x48, 0x30, 0xe6, 0x1c, 0xe0, 0xc9, 0xdd, 0xd4, 0x44,
        0x8b, 0x18, 0x19, 0x13, 0x85, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04,
        0x03, 0x02, 0x30, 0x1e, 0x31, 0x1c, 0x30, 0x1a, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x13,
        0x4d, 0x6f, 0x72, 0x72, 0x6f, 0x77, 0x20, 0x54, 0x65, 0x73, 0x74, 0x20, 0x52, 0x6f, 0x6f,
        0x74, 0x20, 0x43, 0x41, 0x30, 0x20, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x30, 0x38, 0x31,
        0x35, 0x31, 0x36, 0x32, 0x31, 0x5a, 0x18, 0x0f, 0x32, 0x30, 0x39, 0x35, 0x30, 0x35, 0x32,
        0x30, 0x31, 0x35, 0x31, 0x36, 0x32, 0x31, 0x5a, 0x30, 0x23, 0x31, 0x21, 0x30, 0x1f, 0x06,
        0x03, 0x55, 0x04, 0x03, 0x0c, 0x18, 0x69, 0x6d, 0x61, 0x70, 0x2e, 0x73, 0x6f, 0x75, 0x72,
        0x63, 0x65, 0x2e, 0x65, 0x78, 0x61, 0x6d, 0x70, 0x6c, 0x65, 0x2e, 0x74, 0x65, 0x73, 0x74,
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0xdb, 0x80, 0xa6,
        0x56, 0x0b, 0x39, 0x3a, 0x1f, 0x1a, 0xd4, 0x88, 0x0a, 0xdc, 0x84, 0xb4, 0xea, 0xa4, 0x2a,
        0x25, 0x39, 0xce, 0xc4, 0x3f, 0x1b, 0x6b, 0x46, 0x4c, 0x83, 0x84, 0x43, 0xba, 0x8e, 0x9b,
        0x53, 0x92, 0x1c, 0x67, 0x49, 0x5c, 0xfd, 0x6c, 0x15, 0x1e, 0x40, 0x80, 0x1a, 0x0a, 0x0d,
        0x35, 0x79, 0x08, 0x1a, 0xab, 0xd5, 0x4c, 0xff, 0x00, 0x26, 0xe8, 0x42, 0x8a, 0xa9, 0x27,
        0x23, 0xa3, 0x72, 0x30, 0x70, 0x30, 0x0c, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff,
        0x04, 0x02, 0x30, 0x00, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04,
        0x04, 0x03, 0x02, 0x07, 0x80, 0x30, 0x13, 0x06, 0x03, 0x55, 0x1d, 0x25, 0x04, 0x0c, 0x30,
        0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01, 0x30, 0x3b, 0x06, 0x03,
        0x55, 0x1d, 0x11, 0x04, 0x34, 0x30, 0x32, 0x82, 0x18, 0x69, 0x6d, 0x61, 0x70, 0x2e, 0x73,
        0x6f, 0x75, 0x72, 0x63, 0x65, 0x2e, 0x65, 0x78, 0x61, 0x6d, 0x70, 0x6c, 0x65, 0x2e, 0x74,
        0x65, 0x73, 0x74, 0x82, 0x16, 0x69, 0x6d, 0x61, 0x70, 0x2e, 0x64, 0x65, 0x73, 0x74, 0x2e,
        0x65, 0x78, 0x61, 0x6d, 0x70, 0x6c, 0x65, 0x2e, 0x74, 0x65, 0x73, 0x74, 0x30, 0x0a, 0x06,
        0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x48, 0x00, 0x30, 0x45, 0x02,
        0x20, 0x40, 0x71, 0x86, 0x4e, 0xdd, 0x52, 0x62, 0x60, 0xc3, 0xb3, 0xd1, 0x55, 0x24, 0x44,
        0x34, 0x27, 0x0e, 0x13, 0xa8, 0xa8, 0x8c, 0x6f, 0x2e, 0x04, 0xe8, 0x7c, 0x1c, 0xff, 0xcf,
        0xe0, 0x91, 0x1a, 0x02, 0x21, 0x00, 0xd8, 0xee, 0x9f, 0xaf, 0xd1, 0xf0, 0x32, 0x01, 0xc8,
        0x5f, 0xa1, 0xef, 0x33, 0xf5, 0x8f, 0x40, 0xc5, 0xf4, 0x12, 0x40, 0xa5, 0xb8, 0x04, 0x39,
        0x54, 0x93, 0xe4, 0x1b, 0x3f, 0x62, 0x8f, 0xa7,
    ];
    const TEST_TLS_KEY_DER: &[u8] = &[
        0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d,
        0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30,
        0x6b, 0x02, 0x01, 0x01, 0x04, 0x20, 0xd8, 0x83, 0xf9, 0x75, 0x9b, 0x8d, 0xf0, 0x18, 0x48,
        0xaf, 0x0a, 0x36, 0x39, 0xc0, 0x66, 0xa0, 0xa9, 0xb8, 0x9d, 0x26, 0xfd, 0xae, 0xb7, 0xb8,
        0xb2, 0x54, 0xa8, 0x9e, 0xf3, 0x48, 0xc6, 0x85, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0xdb,
        0x80, 0xa6, 0x56, 0x0b, 0x39, 0x3a, 0x1f, 0x1a, 0xd4, 0x88, 0x0a, 0xdc, 0x84, 0xb4, 0xea,
        0xa4, 0x2a, 0x25, 0x39, 0xce, 0xc4, 0x3f, 0x1b, 0x6b, 0x46, 0x4c, 0x83, 0x84, 0x43, 0xba,
        0x8e, 0x9b, 0x53, 0x92, 0x1c, 0x67, 0x49, 0x5c, 0xfd, 0x6c, 0x15, 0x1e, 0x40, 0x80, 0x1a,
        0x0a, 0x0d, 0x35, 0x79, 0x08, 0x1a, 0xab, 0xd5, 0x4c, 0xff, 0x00, 0x26, 0xe8, 0x42, 0x8a,
        0xa9, 0x27, 0x23,
    ];

    #[test]
    fn connect_cross_mailbox_imap_uses_verified_tls_and_rejects_mismatched_host_or_crlf() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::io::{BufRead as _, Write as _};

        let ca_cert = CertificateDer::from(TEST_TLS_CA_DER.to_vec());
        let leaf_cert = CertificateDer::from(TEST_TLS_LEAF_DER.to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(TEST_TLS_KEY_DER.to_vec()));
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let srv_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![leaf_cert], key)
                .unwrap(),
        );
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca_cert).unwrap();
        let cli_cfg = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let mut tls_conn = rustls::ServerConnection::new(srv_cfg.clone()).unwrap();
                while tls_conn.is_handshaking() {
                    if tls_conn.complete_io(&mut tcp).is_err() {
                        break;
                    }
                }
                if tls_conn.is_handshaking() {
                    continue;
                }
                let mut stream = rustls::StreamOwned::new(tls_conn, tcp);
                let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 UIDPLUS MOVE] TLS ready\r\n");
                let _ = stream.flush();
                let mut reader = StdBufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) > 0 && line.contains("CAPABILITY") {
                    let _ = reader
                        .get_mut()
                        .write_all(b"* CAPABILITY IMAP4rev1 UIDPLUS MOVE\r\nT1 OK CAPABILITY\r\n");
                    let _ = reader.get_mut().flush();
                }
            }
        });

        let mut _global_guard = crate::test_support::GlobalTestGuard::acquire();
        _global_guard.set_env("MORROW_MAIL_TEST_LOOPBACK_JSON", None);
        let mut host = TestHost::new("cross-tls");
        host.secrets.insert("acc-tls".into(), "pw-tls-1".into());
        let _tls_guard = TlsOverrideGuard::set(port, cli_cfg);

        // 1. Valid SAN host succeeds TLS handshake and encrypted IMAP exchange.
        let mut sess = connect_cross_mailbox_imap(
            &mut host,
            &CrossMailboxImapRequest {
                account_id: "acc-tls".into(),
                username: "user@example.test".into(),
                imap_host: "imap.source.example.test".into(),
                imap_port: 993,
                imap_tls: true,
                auth_kind: "password".into(),
                is_dest: false,
                force_oauth_refresh: false,
            },
        )
        .unwrap();
        assert_eq!(sess.credential, "pw-tls-1");
        assert!(!sess.can_retry_oauth);
        let mut reader = StdBufReader::new(&mut sess.stream);
        let mut greeting = String::new();
        reader.read_line(&mut greeting).unwrap();
        assert!(greeting.starts_with("* OK [CAPABILITY"));
        reader.get_mut().write_all(b"T1 CAPABILITY\r\n").unwrap();
        reader.get_mut().flush().unwrap();
        let mut cap_resp = String::new();
        reader.read_line(&mut cap_resp).unwrap();
        assert!(cap_resp.contains("UIDPLUS MOVE"));

        // 2. Hostname mismatch fails TLS certificate verification immediately.
        let bad_host = connect_cross_mailbox_imap(
            &mut host,
            &CrossMailboxImapRequest {
                account_id: "acc-tls".into(),
                username: "user@example.test".into(),
                imap_host: "imap.wrong.example.test".into(),
                imap_port: 993,
                imap_tls: true,
                auth_kind: "password".into(),
                is_dest: true,
                force_oauth_refresh: false,
            },
        );
        assert!(matches!(
            bad_host,
            Err(CrossMailboxImapError { code: "PROVIDER_ERROR", ref message })
                if message.contains("certificate verification failed")
        ));

        // 3. CRLF in username or host is rejected before any network I/O.
        let bad_crlf = connect_cross_mailbox_imap(
            &mut host,
            &CrossMailboxImapRequest {
                account_id: "acc-tls".into(),
                username: "user\r\n@example.test".into(),
                imap_host: "imap.source.example.test".into(),
                imap_port: 993,
                imap_tls: true,
                auth_kind: "password".into(),
                is_dest: false,
                force_oauth_refresh: false,
            },
        );
        assert!(matches!(
            bad_crlf,
            Err(CrossMailboxImapError { code: "auth", .. })
        ));

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }

    #[test]
    fn r3_w2a_read_imap_fetch_raw_handles_multiline_continuation_literal() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let raw_msg = b"From: a@ex\r\nSubject: Multiline\r\n\r\nBody!\r\n";
        let wire = format!(
            "* 1 FETCH (UID 42 RFC822.SIZE {}\r\n BODYSTRUCTURE (\"application\" \"pdf\" (\"name\" {{12}}\r\nignored.pdf) NIL NIL \"base64\" 12)\r\n BODY[] {{{}}}\r\n",
            raw_msg.len(),
            raw_msg.len(),
        );
        let mut payload = wire.into_bytes();
        payload.extend_from_slice(raw_msg);
        payload.extend_from_slice(b")\r\nA003 OK UID FETCH\r\n");

        let mut reader = tokio::io::BufReader::new(&payload[..]);
        let got = rt
            .block_on(read_imap_fetch_raw(&mut reader, "A003", 42, 1024 * 1024))
            .expect("multi-line continuation literal must succeed");
        assert_eq!(got, raw_msg);
    }

    #[test]
    fn r3_w2b_transfer_oauth_singleflight_api_base_url_and_bounded_imap_line() {
        use std::sync::{atomic::AtomicUsize, Mutex};

        struct SharedHost {
            dir: PathBuf,
            secrets: Arc<Mutex<HashMap<String, String>>>,
        }
        impl SpokeHost for SharedHost {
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
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                Ok(self.secrets.lock().unwrap().get(account).cloned())
            }
            fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                self.secrets
                    .lock()
                    .unwrap()
                    .insert(account.to_owned(), secret_json.to_owned());
                Ok(())
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                Ok(self.secrets.lock().unwrap().remove(account).is_some())
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        }

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-r3-w2b-transfer-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            json!({ "installed": { "client_id": "cid-1.apps.googleusercontent.com", "client_secret": "sec-1" } }).to_string(),
        )
        .unwrap();
        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, is_draft INTEGER, draft_pending INTEGER);
             INSERT INTO accounts VALUES ('t-oa','u@gmail.com','u@gmail.com','gmail','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'U',NULL,'oauth2','imap',NULL);
             INSERT INTO messages VALUES ('m1','t-oa','INBOX',1,1,'<m1@ex>',NULL,0,0);",
        )
        .unwrap();
        let account = account_by_id(&db, "t-oa").unwrap();
        drop(db);

        let secrets = Arc::new(Mutex::new(HashMap::new()));
        secrets.lock().unwrap().insert(
            "t-oa".to_owned(),
            json!({
                "provider": "google",
                "purpose": "imap",
                "googleClientId": "cid-1.apps.googleusercontent.com",
                "accessToken": "expired-tok",
                "refreshToken": "rt-init",
                "grantedScopes": "https://mail.google.com/",
                "expiresAt": 1,
                "expiresAtMs": 1,
                "apiBaseUrl": "https://custom-api.example.test/v1"
            })
            .to_string(),
        );

        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_hits_srv = Arc::clone(&token_hits);
        let fail_token = Arc::new(AtomicBool::new(false));
        let fail_token_srv = Arc::clone(&fail_token);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let tok_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tok_port = tok_listener.local_addr().unwrap().port();
        tok_listener.set_nonblocking(true).unwrap();
        let tok_srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = tok_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                if fail_token_srv.load(Ordering::SeqCst) {
                    let body = r#"{"error":"temporarily_unavailable"}"#;
                    let http = format!(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(http.as_bytes());
                } else {
                    let n = token_hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    std::thread::sleep(Duration::from_millis(50));
                    let resp = json!({
                        "access_token": format!("fresh-tok-{n}"),
                        "refresh_token": format!("rt-rot-{n}"),
                        "expires_in": 3600
                    })
                    .to_string();
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    );
                    let _ = s.write_all(http.as_bytes());
                }
            }
        });

        // 1. Concurrent dual-thread OAuth refresh must execute single-flight and preserve apiBaseUrl.
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let d = dir.clone();
            let s = Arc::clone(&secrets);
            let acc = account.clone();
            let br = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut h = SharedHost { dir: d, secrets: s };
                let overrides = TestLoopbackEndpoints {
                    token_port: Some(tok_port),
                    now_ms: Some(1_000_000),
                    ..Default::default()
                };
                br.wait();
                ensure_fresh_oauth_for_transfer(&mut h, &acc, &overrides)
                    .unwrap()
                    .1
                    .access_token
            }));
        }
        let tokens: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(tokens, vec!["fresh-tok-1", "fresh-tok-1"]);
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            1,
            "concurrent transfer_io OAuth refreshes must execute single-flight"
        );
        let saved_val: Value =
            serde_json::from_str(secrets.lock().unwrap().get("t-oa").unwrap()).unwrap();
        assert_eq!(
            saved_val.get("apiBaseUrl").and_then(Value::as_str),
            Some("https://custom-api.example.test/v1"),
            "apiBaseUrl must be preserved across OAuth token refresh"
        );

        // 2. Failing forced refresh during IMAP retry must NOT clobber Keychain with expiresAt=1.
        fail_token.store(true, Ordering::SeqCst);
        let imap_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let stop_imap = Arc::clone(&stop);
        imap_listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK ready\r\n");
                let mut rdr = StdBufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                if rdr.read_line(&mut line).unwrap_or(0) > 0 {
                    let _ = s.write_all(b"A001 NO [AUTHENTICATIONFAILED] rejected\r\n");
                }
            }
        });
        {
            let mut h = SharedHost {
                dir: dir.clone(),
                secrets: Arc::clone(&secrets),
            };
            let _loopback = LoopbackGuard::set(
                json!({ "imapPort": imap_port, "tokenPort": tok_port, "nowMs": 1_000_000 }),
            );
            let _ = fetch_source_raw(
                &mut h,
                &TransferFetchRequest {
                    account_id: "t-oa".into(),
                    folder_path: "INBOX".into(),
                    uid: 1,
                    uid_validity: 1,
                    gmail_id: None,
                    max_bytes: 1024 * 1024,
                },
            );
        }
        let after_retry_val: Value =
            serde_json::from_str(secrets.lock().unwrap().get("t-oa").unwrap()).unwrap();
        assert!(
            after_retry_val["expiresAtMs"].as_i64().unwrap_or(0) > 1,
            "failed IMAP retry must not overwrite Keychain with expiresAt=1: {after_retry_val}"
        );
        assert_eq!(
            after_retry_val.get("apiBaseUrl").and_then(Value::as_str),
            Some("https://custom-api.example.test/v1")
        );

        // 2b. connect_cross_mailbox_imap retry reuses token already refreshed by another worker without calling /token.
        fail_token.store(false, Ordering::SeqCst);
        let hits_before_cross = token_hits.load(Ordering::SeqCst);
        {
            let mut h = SharedHost {
                dir: dir.clone(),
                secrets: Arc::clone(&secrets),
            };
            let _loopback = LoopbackGuard::set(
                json!({ "imapPort": imap_port, "tokenPort": tok_port, "nowMs": 1_000_000 }),
            );
            let sess0 = connect_cross_mailbox_imap(
                &mut h,
                &CrossMailboxImapRequest {
                    account_id: "t-oa".into(),
                    username: "u@gmail.com".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_tls: false,
                    auth_kind: "oauth2".into(),
                    is_dest: false,
                    force_oauth_refresh: false,
                },
            )
            .unwrap();
            assert_eq!(sess0.credential, "fresh-tok-1");
            assert!(sess0.can_retry_oauth);

            // Simulate another concurrent worker having already rotated Keychain to fresh-tok-2.
            {
                let mut guard = secrets.lock().unwrap();
                let mut cur: Value = serde_json::from_str(guard.get("t-oa").unwrap()).unwrap();
                cur["accessToken"] = json!("fresh-tok-2");
                cur["refreshToken"] = json!("rt-rot-2");
                guard.insert("t-oa".to_owned(), cur.to_string());
            }

            let sess1 = connect_cross_mailbox_imap(
                &mut h,
                &CrossMailboxImapRequest {
                    account_id: "t-oa".into(),
                    username: "u@gmail.com".into(),
                    imap_host: "127.0.0.1".into(),
                    imap_port: 993,
                    imap_tls: false,
                    auth_kind: "oauth2".into(),
                    is_dest: false,
                    force_oauth_refresh: true,
                },
            )
            .unwrap();
            assert_eq!(sess1.credential, "fresh-tok-2");
            assert!(!sess1.can_retry_oauth);
        }
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            hits_before_cross,
            "retry after concurrent refresh must reuse Keychain token without hitting /token"
        );

        // 3. Unterminated oversized protocol line must abort immediately instead of buffering until timeout.
        let flood_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let flood_port = flood_listener.local_addr().unwrap().port();
        let flood_srv = std::thread::spawn(move || {
            let (mut s, _) = flood_listener.accept().unwrap();
            let chunk = vec![b'A'; 128 * 1024];
            let _ = s.write_all(b"* OK ");
            let _ = s.write_all(&chunk);
            let _ = s.flush();
            std::thread::sleep(Duration::from_secs(3));
        });
        {
            let mut h = SharedHost {
                dir: dir.clone(),
                secrets: Arc::clone(&secrets),
            };
            h.secrets.lock().unwrap().insert("t-pw".into(), "pw".into());
            {
                let db = Connection::open(dir.join("mail.sqlite")).unwrap();
                db.execute(
                    "INSERT INTO accounts VALUES ('t-pw','p@ex','p@ex','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'P',NULL,'password','imap',NULL)",
                    [],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO messages VALUES ('m2','t-pw','INBOX',2,1,'<m2@ex>',NULL,0,0)",
                    [],
                )
                .unwrap();
            }
            let _loopback = LoopbackGuard::set(json!({ "imapPort": flood_port }));
            let started = std::time::Instant::now();
            let err = fetch_source_raw(
                &mut h,
                &TransferFetchRequest {
                    account_id: "t-pw".into(),
                    folder_path: "INBOX".into(),
                    uid: 2,
                    uid_validity: 1,
                    gmail_id: None,
                    max_bytes: 1024 * 1024,
                },
            );
            assert!(err.is_err());
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "oversized unterminated greeting must abort immediately (took {:?})",
                started.elapsed()
            );
        }

        stop.store(true, Ordering::SeqCst);
        let _ = flood_srv.join();
        imap_srv.join().unwrap();
        tok_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r7_read_cross_mailbox_password_accepts_json_primitives_and_mutf7_transfer() {
        let mut secrets = HashMap::new();
        secrets.insert("acct-num".to_owned(), "123456".to_owned());
        secrets.insert("acct-bool".to_owned(), "true".to_owned());
        secrets.insert("acct-null".to_owned(), "null".to_owned());
        secrets.insert("acct-obj".to_owned(), r#"{"password":"real-pw"}"#.to_owned());
        secrets.insert(
            "acct-empty-obj".to_owned(),
            r#"{"password":"","accessToken":""}"#.to_owned(),
        );
        secrets.insert("acct-empty-obj:imap".to_owned(), "987654".to_owned());
        secrets.insert("acct-noncred-json".to_owned(), r#"{"pw":1}"#.to_owned());

        struct MemHost(HashMap<String, String>);
        impl SpokeHost for MemHost {
            fn profile_dir(&self) -> Option<&std::path::Path> {
                None
            }
            fn window(&self) -> morrow_ipc_dispatcher::Window {
                morrow_ipc_dispatcher::Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _ch: &str, _payload: Value) {}
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                Ok(self.0.get(account).cloned())
            }
            fn write_secret(&mut self, account: &str, val: &str) -> Result<(), String> {
                self.0.insert(account.to_owned(), val.to_owned());
                Ok(())
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                Ok(self.0.remove(account).is_some())
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
            fn list_accounts(&self) -> Result<Value, String> {
                Ok(Value::Array(Vec::new()))
            }
            fn open_external_url(&mut self, _url: &str) -> Result<(), String> {
                Ok(())
            }
        }
        let host = MemHost(secrets);
        assert_eq!(
            read_cross_mailbox_password(&host, "acct-num").unwrap(),
            "123456"
        );
        assert_eq!(
            read_cross_mailbox_password(&host, "acct-bool").unwrap(),
            "true"
        );
        assert_eq!(
            read_cross_mailbox_password(&host, "acct-null").unwrap(),
            "null"
        );
        assert_eq!(
            read_cross_mailbox_password(&host, "acct-obj").unwrap(),
            "real-pw"
        );
        assert_eq!(
            read_cross_mailbox_password(&host, "acct-empty-obj").unwrap(),
            "987654"
        );
        assert_eq!(
            read_cross_mailbox_password(&host, "acct-noncred-json").unwrap(),
            r#"{"pw":1}"#
        );

        // Verify SELECT and UID MOVE encode non-ASCII / '&' folder paths as Modified UTF-7.
        use std::io::{BufRead as _, Write as _};
        use std::sync::Mutex;

        struct TransferMemHost {
            dir: PathBuf,
            secrets: Arc<Mutex<HashMap<String, String>>>,
        }
        impl SpokeHost for TransferMemHost {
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
            fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
                Ok(self.secrets.lock().unwrap().get(account).cloned())
            }
            fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
                self.secrets
                    .lock()
                    .unwrap()
                    .insert(account.to_owned(), secret_json.to_owned());
                Ok(())
            }
            fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
                Ok(self.secrets.lock().unwrap().remove(account).is_some())
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-r7-transfer-mutf7-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, message_id TEXT, gmail_id TEXT, is_draft INTEGER, draft_pending INTEGER);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO accounts VALUES ('t-m7','u@ex.test','u@ex.test','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'U',NULL,'password','imap',NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders VALUES ('t-m7','R&D','R&D',NULL,NULL),('t-m7','垃圾桶','垃圾桶','deleteditems',NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('m-m7','t-m7','R&D',7,1,'<m@ex.test>',NULL,0,0)",
            [],
        )
        .unwrap();
        drop(db);

        let captured_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let cmds_srv = Arc::clone(&captured_cmds);
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let raw_mime = b"From: a@ex.test\r\nSubject: mUTF7\r\n\r\nBody";
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut rdr = std::io::BufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE] ready\r\n");
                let _ = s.flush();
                loop {
                    let mut line = String::new();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']).to_owned();
                    cmds_srv.lock().unwrap().push(cmd.clone());
                    let tag = cmd.split_whitespace().next().unwrap_or("");
                    if cmd.starts_with("A001 LOGIN ") {
                        let _ = s.write_all(b"A001 OK login ok\r\n");
                    } else if cmd.contains(" SELECT ") {
                        let _ = s.write_all(
                            format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{tag} OK SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if cmd.contains(" UID FETCH ") {
                        let resp = format!(
                            "* 1 FETCH (UID 7 RFC822.SIZE {} BODY[] {{{}}}\r\n",
                            raw_mime.len(),
                            raw_mime.len()
                        );
                        let _ = s.write_all(resp.as_bytes());
                        let _ = s.write_all(raw_mime);
                        let _ = s.write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
                    } else if cmd.contains(" UID MOVE ") {
                        let _ = s.write_all(format!("{tag} OK UID MOVE\r\n").as_bytes());
                    } else if cmd.ends_with(" LOGOUT") {
                        let _ = s.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                    let _ = s.flush();
                }
            }
        });

        let secrets = Arc::new(Mutex::new(HashMap::from([(
            "t-m7".to_owned(),
            "123456".to_owned(),
        )])));
        let mut h = TransferMemHost {
            dir: dir.clone(),
            secrets,
        };
        let _loopback = LoopbackGuard::set(json!({ "imapPort": port }));
        let fetched = fetch_source_raw(
            &mut h,
            &TransferFetchRequest {
                account_id: "t-m7".into(),
                folder_path: "R&D".into(),
                uid: 7,
                uid_validity: 1,
                gmail_id: None,
                max_bytes: 1024 * 1024,
            },
        )
        .unwrap();
        assert_eq!(fetched, raw_mime);

        let moved = remove_transfer_source(
            &mut h,
            &TransferRemoveRequest {
                account_id: "t-m7".into(),
                email_id: "m-m7".into(),
                folder_path: "R&D".into(),
                uid: 7,
                uid_validity: 1,
                gmail_id: None,
                rfc_message_id: None,
                source_key: "t-m7:R&D:7".into(),
            },
        );
        assert!(matches!(moved, TransferRemoveOutcome::Removed { .. }), "{moved:?}");

        let cmds = captured_cmds.lock().unwrap();
        assert!(
            cmds.iter().any(|c| c.contains("SELECT \"R&-D\"")),
            "expected mUTF-7 SELECT \"R&-D\" in {cmds:?}"
        );
        let expected_trash_wire = crate::transport::encode_imap_mutf7("垃圾桶");
        assert!(
            cmds.iter()
                .any(|c| c.contains(&format!("UID MOVE 7 \"{expected_trash_wire}\""))),
            "expected mUTF-7 UID MOVE to Trash ({expected_trash_wire}) in {cmds:?}"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = srv.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r13_s8_transfer_io_127_0_0_1_enforces_tls_when_imap_tls_true() {
        let mut _global_guard = crate::test_support::GlobalTestGuard::acquire();
        _global_guard.set_env("MORROW_MAIL_TEST_LOOPBACK_JSON", None);
        crate::transport::set_online(true);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let wire = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let wire_srv = Arc::clone(&wire);
        let raw_mime = b"From: a@ex.test\r\nSubject: Plain\r\n\r\nBody";
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = tcp.set_nonblocking(false);
                let _ = tcp.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = tcp.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE] ready\r\n");
                let _ = tcp.flush();
                let mut buf = [0u8; 4096];
                'conn: loop {
                    let n = tcp.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break 'conn;
                    }
                    wire_srv.lock().unwrap().extend_from_slice(&buf[..n]);
                    let txt = String::from_utf8_lossy(&buf[..n]);
                    for line in txt.lines() {
                        let cmd = line.trim_end_matches('\r');
                        let tag = cmd.split_whitespace().next().unwrap_or("");
                        if cmd.starts_with("A001 LOGIN ") {
                            let _ = tcp.write_all(b"A001 OK login ok\r\n");
                        } else if cmd.contains(" SELECT ") {
                            let _ = tcp.write_all(
                                format!(
                                    "* 1 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{tag} OK SELECT\r\n"
                                )
                                .as_bytes(),
                            );
                        } else if cmd.contains(" UID FETCH ") {
                            let hdr = format!(
                                "* 1 FETCH (UID 7 RFC822.SIZE {} BODY[] {{{}}}\r\n",
                                raw_mime.len(),
                                raw_mime.len()
                            );
                            let _ = tcp.write_all(hdr.as_bytes());
                            let _ = tcp.write_all(raw_mime);
                            let _ = tcp.write_all(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
                        } else if cmd.contains(" UID MOVE ") {
                            let _ = tcp.write_all(format!("{tag} OK MOVE\r\n").as_bytes());
                        } else if cmd.ends_with(" LOGOUT") {
                            let _ = tcp.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes());
                            let _ = tcp.flush();
                            break 'conn;
                        }
                        let _ = tcp.flush();
                    }
                }
            }
        });

        let mut host = TestHost::new("r13-s8-127-tls");
        host.secrets.insert("t-tls".into(), "pw-127-secret".into());
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, message_id TEXT, gmail_id TEXT, is_draft INTEGER, draft_pending INTEGER);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO accounts VALUES ('t-tls','u@ex.test','u@ex.test','custom','127.0.0.1',?1,1,'127.0.0.1',465,1,'/',NULL,1700000000,'U',NULL,'password','imap',NULL)",
            [i64::from(port)],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders VALUES ('t-tls','INBOX','Inbox','inbox',NULL),('t-tls','Trash','Trash','deleteditems',NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('m-tls','t-tls','INBOX',7,1,'<m@ex.test>',NULL,0,0)",
            [],
        )
        .unwrap();
        drop(db);

        let fetch_res = fetch_source_raw(
            &mut host,
            &TransferFetchRequest {
                account_id: "t-tls".into(),
                folder_path: "INBOX".into(),
                uid: 7,
                uid_validity: 1,
                gmail_id: None,
                max_bytes: 1024 * 1024,
            },
        );
        assert!(matches!(fetch_res, Err(TransferFetchError::Failed { .. })));

        let remove_res = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "t-tls".into(),
                email_id: "m-tls".into(),
                folder_path: "INBOX".into(),
                uid: 7,
                uid_validity: 1,
                gmail_id: None,
                rfc_message_id: None,
                source_key: "t-tls:INBOX:7".into(),
            },
        );
        assert!(matches!(
            remove_res,
            TransferRemoveOutcome::NotRemoved { .. }
        ));

        let cross_res = connect_cross_mailbox_imap(
            &mut host,
            &CrossMailboxImapRequest {
                account_id: "t-tls".into(),
                username: "u@ex.test".into(),
                imap_host: "127.0.0.1".into(),
                imap_port: port,
                imap_tls: true,
                auth_kind: "password".into(),
                is_dest: false,
                force_oauth_refresh: false,
            },
        );
        assert!(matches!(
            cross_res,
            Err(CrossMailboxImapError {
                code: "PROVIDER_ERROR",
                ..
            })
        ));

        let leaked = String::from_utf8_lossy(&wire.lock().unwrap()).to_ascii_lowercase();
        assert!(!leaked.contains("login"), "leaked LOGIN: {leaked:?}");
        assert!(
            !leaked.contains("authenticate"),
            "leaked AUTHENTICATE: {leaked:?}"
        );
        assert!(
            !leaked.contains("pw-127-secret"),
            "leaked password: {leaked:?}"
        );

        // Explicit imap_tls=false still permits plaintext 127.0.0.1 connections.
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute("UPDATE accounts SET imap_tls = 0 WHERE id = 't-tls'", [])
            .unwrap();
        drop(db);

        let plain_fetched = fetch_source_raw(
            &mut host,
            &TransferFetchRequest {
                account_id: "t-tls".into(),
                folder_path: "INBOX".into(),
                uid: 7,
                uid_validity: 1,
                gmail_id: None,
                max_bytes: 1024 * 1024,
            },
        )
        .expect("explicit imap_tls=false must still fetch plaintext");
        assert_eq!(plain_fetched, raw_mime);

        let mut cross_plain = connect_cross_mailbox_imap(
            &mut host,
            &CrossMailboxImapRequest {
                account_id: "t-tls".into(),
                username: "u@ex.test".into(),
                imap_host: "127.0.0.1".into(),
                imap_port: port,
                imap_tls: false,
                auth_kind: "password".into(),
                is_dest: false,
                force_oauth_refresh: false,
            },
        )
        .expect("explicit imap_tls=false must connect");
        let mut greeting = String::new();
        StdBufReader::new(&mut cross_plain.stream)
            .read_line(&mut greeting)
            .unwrap();
        assert!(is_imap_untagged_ok(&greeting));
        drop(cross_plain);

        let plain_removed = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "t-tls".into(),
                email_id: "m-tls".into(),
                folder_path: "INBOX".into(),
                uid: 7,
                uid_validity: 1,
                gmail_id: None,
                rfc_message_id: None,
                source_key: "t-tls:INBOX:7".into(),
            },
        );
        assert!(
            matches!(plain_removed, TransferRemoveOutcome::Removed { .. }),
            "explicit imap_tls=false must remove source: {plain_removed:?}"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = srv.join();
    }

    #[test]
    fn r13_s8_read_imap_fetch_raw_uid_state_machine() {
        let rt = tokio_rt().unwrap();
        let run = |wire: &[u8]| {
            let mut reader = BufReader::new(wire);
            rt.block_on(read_imap_fetch_raw(&mut reader, "A003", 42, 1024 * 1024))
        };

        // 1. Missing UID in FETCH record carrying BODY[] must be rejected.
        let missing_uid = b"* 1 FETCH (BODY[] {5}\r\nhello)\r\nA003 OK\r\n";
        assert!(
            run(missing_uid).is_err_and(|e| e.contains("mismatched UID")),
            "FETCH lacking UID must fail"
        );

        // 2. Wrong UID in FETCH record must be rejected (including pre-allocation when UID precedes literal).
        let wrong_uid = b"* 1 FETCH (UID 99 BODY[] {5}\r\nhello)\r\nA003 OK\r\n";
        assert!(
            run(wrong_uid).is_err_and(|e| e.contains("mismatched UID")),
            "FETCH with wrong UID must fail"
        );
        let wrong_uid_huge_len = b"* 1 FETCH (UID 99 BODY[] {999999999}\r\n";
        assert!(
            run(wrong_uid_huge_len).is_err_and(|e| e.contains("mismatched UID")),
            "wrong UID before literal must reject before allocating buffer"
        );

        // 3. RFC 3501 trailing UID after BODY[] plus unsolicited FLAGS FETCH records must succeed.
        let trailing_and_unsolicited = b"* 2 FETCH (UID 99 FLAGS (\\Seen))\r\n* 1 FETCH (BODY[] {5}\r\nhello UID 42 RFC822.SIZE 5)\r\n* 3 FETCH (UID 101 FLAGS (\\Flagged))\r\nA003 OK\r\n";
        assert_eq!(run(trailing_and_unsolicited).unwrap(), b"hello");

        // 4. Duplicate BODY[] across FETCH records must be rejected.
        let duplicate = b"* 1 FETCH (UID 42 BODY[] {5}\r\nhello)\r\n* 2 FETCH (UID 42 BODY[] {5}\r\nworld)\r\nA003 OK\r\n";
        assert!(run(duplicate).is_err());
    }

    #[test]
    fn r13_s8_imap_ok_case_insensitive_word_boundary() {
        assert!(is_imap_untagged_ok("* ok ready\r\n"));
        assert!(is_imap_untagged_ok("* Ok [CAPABILITY IMAP4rev1]\r\n"));
        assert!(!is_imap_untagged_ok("* OKAY\r\n"));

        assert_eq!(
            match_imap_tagged_status("A001 ok Logged in", "A001"),
            Some(true)
        );
        assert_eq!(
            match_imap_tagged_status("A002 Ok [READ-WRITE] SELECT", "A002"),
            Some(true)
        );
        assert_eq!(match_imap_tagged_status("A001 OKAY", "A001"), Some(false));
        assert_eq!(match_imap_tagged_status("A003 OK_NO", "A003"), Some(false));
        assert_eq!(match_imap_tagged_status("A001OK", "A001"), None);

        let rt = tokio_rt().unwrap();
        let auth_wire = b"A001 ok Logged in\r\n";
        let mut auth_rd = BufReader::new(&auth_wire[..]);
        let mut sink = Vec::new();
        let (ok, _, _) = rt
            .block_on(authenticate_imap_session(
                &mut auth_rd,
                &mut sink,
                "A001 LOGIN u p\r\n",
            ))
            .unwrap();
        assert!(ok);

        let sel_wire = b"* 1 EXISTS\r\nA002 Ok [READ-WRITE] SELECT\r\n";
        let mut sel_rd = BufReader::new(&sel_wire[..]);
        let (sel_ok, _, _) = rt
            .block_on(read_imap_tagged_lines(&mut sel_rd, "A002"))
            .unwrap();
        assert!(sel_ok);

        let fetch_ok = b"* 1 FETCH (UID 42 BODY[] {5}\r\nhello)\r\nA003 ok UID FETCH\r\n";
        let mut fetch_rd = BufReader::new(&fetch_ok[..]);
        assert_eq!(
            rt.block_on(read_imap_fetch_raw(&mut fetch_rd, "A003", 42, 1024))
                .unwrap(),
            b"hello"
        );

        let fetch_okay = b"* 1 FETCH (UID 42 BODY[] {5}\r\nhello)\r\nA003 OKAY\r\n";
        let mut fetch_bad_rd = BufReader::new(&fetch_okay[..]);
        assert!(rt
            .block_on(read_imap_fetch_raw(&mut fetch_bad_rd, "A003", 42, 1024))
            .is_err());
    }

    #[test]
    fn imap_move_copyuid_parsing_and_missing_copyuid_resync_fallback() {
        assert_eq!(
            extract_imap_copyuid(&[
                "* OK [COPYUID 77 10 901] Moved".to_owned(),
                "A004 OK UID MOVE".to_owned(),
            ]),
            Some((77, 901))
        );
        assert_eq!(
            extract_imap_copyuid(&["A004 ok [copyuid 88 20:21 501,502] UID MOVE".to_owned()]),
            Some((88, 501))
        );
        assert_eq!(
            extract_imap_copyuid(&["A004 OK UID MOVE".to_owned()]),
            None
        );
        assert_eq!(
            extract_imap_copyuid(&["* OK [COPYUID 0 10 901] bad".to_owned()]),
            None
        );

        let mut host = TestHost::new("imap-missing-copyuid");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, uid_cursor INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, initial_sync_done INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, unread INTEGER NOT NULL DEFAULT 0, is_draft INTEGER, draft_pending INTEGER);
             INSERT INTO accounts VALUES ('imap-nc','u@imap.invalid','u@imap.invalid','imap','127.0.0.1',993,0,'127.0.0.1',465,0,'/',1700000000,'password','imap',NULL);
             INSERT INTO folders VALUES ('imap-nc','INBOX','Inbox','inbox',NULL,1,1,42,1700000000000,1),('imap-nc','Trash','Trash','deleteditems',NULL,0,0,77,1700000000000,1);
             INSERT INTO messages VALUES ('m-nc','imap-nc','INBOX',42,99,'<m-nc@imap.invalid>',NULL,1,0,0);",
        )
        .unwrap();
        drop(db);
        host.write_secret("imap-nc", "secret-pw").unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE] ready\r\n");
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let mut parts = trimmed.splitn(3, ' ');
                    let tag = parts.next().unwrap_or("A001");
                    let cmd = parts.next().unwrap_or("").to_ascii_uppercase();
                    let rest = parts.next().unwrap_or("");
                    match cmd.as_str() {
                        "LOGIN" => {
                            let _ = s.write_all(
                                format!("{tag} OK [CAPABILITY IMAP4rev1 MOVE] Logged in\r\n")
                                    .as_bytes(),
                            );
                        }
                        "SELECT" => {
                            let _ = s.write_all(
                                format!(
                                    "* 1 EXISTS\r\n* OK [UIDVALIDITY 99] ok\r\n{tag} OK SELECT\r\n"
                                )
                                .as_bytes(),
                            );
                        }
                        "UID" if rest.to_ascii_uppercase().starts_with("MOVE 42 ") => {
                            // Intentionally omit [COPYUID ...].
                            let _ = s.write_all(format!("{tag} OK UID MOVE\r\n").as_bytes());
                        }
                        "LOGOUT" => {
                            let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                            break;
                        }
                        _ => {
                            let _ = s.write_all(format!("{tag} BAD unsupported\r\n").as_bytes());
                        }
                    }
                    line.clear();
                }
            }
        });

        let _loopback = LoopbackGuard::set(json!({ "imapPort": port }));
        let moved = remove_transfer_source(
            &mut host,
            &TransferRemoveRequest {
                account_id: "imap-nc".into(),
                email_id: "m-nc".into(),
                folder_path: "INBOX".into(),
                uid: 42,
                uid_validity: 99,
                gmail_id: None,
                rfc_message_id: Some("<m-nc@imap.invalid>".into()),
                source_key: "sk-imap-nc".into(),
            },
        );
        assert!(
            matches!(
                moved,
                TransferRemoveOutcome::Removed {
                    cache_refresh_pending: true,
                    ..
                }
            ),
            "{moved:?}"
        );

        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        let remaining_cnt: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'imap-nc'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_cnt, 0, "missing COPYUID must drop source row instead of retaining stale uid/uid_validity in Trash");

        let (inbox_total, inbox_unread): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'imap-nc' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((inbox_total, inbox_unread), (0, 0));

        let (trash_total, trash_unread, trash_cursor, trash_synced, trash_done): (
            i64,
            i64,
            i64,
            Option<i64>,
            i64,
        ) = db
            .query_row(
                "SELECT total, unread, uid_cursor, synced_at, initial_sync_done FROM folders WHERE account_id = 'imap-nc' AND path = 'Trash'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (trash_total, trash_unread, trash_cursor, trash_synced, trash_done),
            (0, 0, 0, None, 0)
        );

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }

    fn spawn_loopback_oauth_token_server(
        stop: Arc<AtomicBool>,
        next_token: &'static str,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>, std::thread::JoinHandle<()>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                calls_srv.fetch_add(1, Ordering::SeqCst);
                let resp = json!({
                    "access_token": next_token,
                    "expires_in": 3600
                })
                .to_string();
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.len(),
                    resp
                );
                let _ = s.write_all(http.as_bytes());
            }
        });
        (port, calls, handle)
    }

    #[test]
    fn gmail_fetch_raw_retries_once_after_http_401_refresh() {
        let mut host = TestHost::new("gmail-fetch-401");
        let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, is_draft INTEGER, draft_pending INTEGER);
             INSERT INTO accounts VALUES ('g401','u@gmail.com','u@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',1700000000,'oauth2','gmail_api',1);
             INSERT INTO folders VALUES ('g401','INBOX','Inbox','inbox','INBOX');
             INSERT INTO messages VALUES ('m1','g401','INBOX',10,1,'<m1@example.invalid>','gm-401',0,0);",
        )
        .unwrap();
        drop(db);

        write_test_google_oauth(&host);
        host.write_secret(
            "g401",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "googleClientId": "cid-1.apps.googleusercontent.com",
                "accessToken": "stale-tok",
                "refreshToken": "rt-1",
                "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                "expiresAtMs": 9_999_999_999_999i64
            })
            .to_string(),
        )
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let (tok_port, tok_calls, tok_srv) =
            spawn_loopback_oauth_token_server(Arc::clone(&stop), "fresh-tok");

        let raw_eml = b"From: Alice <alice@example.invalid>\r\nSubject: Retry\r\n\r\nHi\r\n";
        let raw_b64 = URL_SAFE_NO_PAD.encode(raw_eml);
        let always_401 = Arc::new(AtomicBool::new(false));
        let always_401_srv = Arc::clone(&always_401);
        let get_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let get_calls_srv = Arc::clone(&get_calls);
        let stop_api = Arc::clone(&stop);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let gmail_port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let api_srv = std::thread::spawn(move || {
            while !stop_api.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut auth_header = String::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("authorization:") {
                        auth_header = v.trim().to_owned();
                    }
                }
                get_calls_srv.fetch_add(1, Ordering::SeqCst);
                let (status, resp_json) =
                    if always_401_srv.load(Ordering::SeqCst) || auth_header == "bearer stale-tok" {
                        (
                            "401 Unauthorized",
                            json!({ "error": { "code": 401, "message": "Invalid Credentials" } })
                                .to_string(),
                        )
                    } else {
                        ("200 OK", json!({ "id": "gm-401", "raw": raw_b64 }).to_string())
                    };
                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        let _loopback = LoopbackGuard::set(json!({
            "gmailPort": gmail_port,
            "tokenPort": tok_port,
            "nowMs": 60_000
        }));

        // 1. Stale token triggers HTTP 401 -> single forced refresh -> retry succeeds.
        let fetched = fetch_source_raw(
            &mut host,
            &TransferFetchRequest {
                account_id: "g401".into(),
                folder_path: "INBOX".into(),
                uid: 10,
                uid_validity: 1,
                gmail_id: Some("gm-401".into()),
                max_bytes: 1024 * 1024,
            },
        )
        .unwrap();
        assert_eq!(fetched, raw_eml);
        assert_eq!(tok_calls.load(Ordering::SeqCst), 1);
        assert_eq!(get_calls.load(Ordering::SeqCst), 2);

        // 2. Persistent HTTP 401 stops after at most one forced refresh retry.
        always_401.store(true, Ordering::SeqCst);
        tok_calls.store(0, Ordering::SeqCst);
        get_calls.store(0, Ordering::SeqCst);
        let err = fetch_source_raw(
            &mut host,
            &TransferFetchRequest {
                account_id: "g401".into(),
                folder_path: "INBOX".into(),
                uid: 10,
                uid_validity: 1,
                gmail_id: Some("gm-401".into()),
                max_bytes: 1024 * 1024,
            },
        )
        .unwrap_err();
        assert!(matches!(err, TransferFetchError::Failed { message, .. } if message.contains("401")));
        assert_eq!(tok_calls.load(Ordering::SeqCst), 1);
        assert_eq!(get_calls.load(Ordering::SeqCst), 2);

        stop.store(true, Ordering::SeqCst);
        api_srv.join().unwrap();
        tok_srv.join().unwrap();
    }

    #[test]
    fn gmail_remove_source_label_retries_once_after_http_401_refresh() {
        let stop = Arc::new(AtomicBool::new(false));
        let (tok_port, tok_calls, tok_srv) =
            spawn_loopback_oauth_token_server(Arc::clone(&stop), "fresh-tok");

        let labels_401_once = Arc::new(AtomicBool::new(false));
        let labels_401_once_srv = Arc::clone(&labels_401_once);
        let modify_401_once = Arc::new(AtomicBool::new(false));
        let modify_401_once_srv = Arc::clone(&modify_401_once);
        let verify_401_once = Arc::new(AtomicBool::new(false));
        let verify_401_once_srv = Arc::clone(&verify_401_once);
        let modify_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let modify_calls_srv = Arc::clone(&modify_calls);
        let stop_api = Arc::clone(&stop);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let gmail_port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let api_srv = std::thread::spawn(move || {
            while !stop_api.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let (status, resp_json) = if target == "/gmail/v1/users/me/labels" {
                    if labels_401_once_srv.swap(false, Ordering::SeqCst) {
                        ("401 Unauthorized", "{}".to_owned())
                    } else {
                        (
                            "200 OK",
                            json!({ "labels": [{ "id": "Label_Work", "name": "Work" }] })
                                .to_string(),
                        )
                    }
                } else if target.ends_with("/modify") {
                    modify_calls_srv.fetch_add(1, Ordering::SeqCst);
                    if modify_401_once_srv.swap(false, Ordering::SeqCst) {
                        ("401 Unauthorized", "{}".to_owned())
                    } else {
                        ("200 OK", json!({ "id": "gm-r", "labelIds": [] }).to_string())
                    }
                } else if target.ends_with("?format=metadata") {
                    if verify_401_once_srv.swap(false, Ordering::SeqCst) {
                        ("401 Unauthorized", "{}".to_owned())
                    } else {
                        ("200 OK", json!({ "id": "gm-r", "labelIds": [] }).to_string())
                    }
                } else {
                    ("200 OK", "{}".to_owned())
                };
                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        let _loopback = LoopbackGuard::set(json!({
            "gmailPort": gmail_port,
            "tokenPort": tok_port,
            "nowMs": 60_000
        }));

        let run_case = |name: &str, provider_id_sql: &str, folder_path: &str| {
            let mut host = TestHost::new(name);
            let db = Connection::open(host.dir.join("mail.sqlite")).unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, created_at INTEGER, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
                 CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, uid INTEGER, uid_validity INTEGER, rfc_message_id TEXT, gmail_id TEXT, is_draft INTEGER, draft_pending INTEGER);
                 INSERT INTO accounts VALUES ('gr','u@gmail.com','u@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',1700000000,'oauth2','gmail_api',1);
                 INSERT INTO folders VALUES ('gr','{folder_path}','{folder_path}',NULL,{provider_id_sql});
                 INSERT INTO gmail_messages VALUES ('gr','gm-r',10,'[\"Label_Work\"]');
                 INSERT INTO messages VALUES ('m1','gr','{folder_path}',10,1,'<mr@example.invalid>','gm-r',0,0);"
            ))
            .unwrap();
            drop(db);
            write_test_google_oauth(&host);
            host.write_secret(
                "gr",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-1.apps.googleusercontent.com",
                    "accessToken": "stale-tok",
                    "refreshToken": "rt-1",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 9_999_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
            remove_transfer_source(
                &mut host,
                &TransferRemoveRequest {
                    account_id: "gr".into(),
                    email_id: "m1".into(),
                    folder_path: folder_path.into(),
                    uid: 10,
                    uid_validity: 1,
                    gmail_id: Some("gm-r".into()),
                    rfc_message_id: Some("<mr@example.invalid>".into()),
                    source_key: format!("sk-{name}"),
                },
            )
        };

        // 1. 401 during /labels lookup refreshes once and succeeds.
        labels_401_once.store(true, Ordering::SeqCst);
        tok_calls.store(0, Ordering::SeqCst);
        modify_calls.store(0, Ordering::SeqCst);
        let r1 = run_case("gmail-rm-401-labels", "NULL", "Work");
        assert!(matches!(r1, TransferRemoveOutcome::Removed { cache_refresh_pending: false, .. }), "{r1:?}");
        assert_eq!(tok_calls.load(Ordering::SeqCst), 1);
        assert_eq!(modify_calls.load(Ordering::SeqCst), 1);

        // 2. 401 during /modify refreshes once and retries /modify once.
        modify_401_once.store(true, Ordering::SeqCst);
        tok_calls.store(0, Ordering::SeqCst);
        modify_calls.store(0, Ordering::SeqCst);
        let r2 = run_case("gmail-rm-401-modify", "'Label_Work'", "Work");
        assert!(matches!(r2, TransferRemoveOutcome::Removed { cache_refresh_pending: false, .. }), "{r2:?}");
        assert_eq!(tok_calls.load(Ordering::SeqCst), 1);
        assert_eq!(modify_calls.load(Ordering::SeqCst), 2);

        // 3. 401 during verify GET refreshes once without re-issuing /modify.
        verify_401_once.store(true, Ordering::SeqCst);
        tok_calls.store(0, Ordering::SeqCst);
        modify_calls.store(0, Ordering::SeqCst);
        let r3 = run_case("gmail-rm-401-verify", "'Label_Work'", "Work");
        assert!(matches!(r3, TransferRemoveOutcome::Removed { cache_refresh_pending: false, .. }), "{r3:?}");
        assert_eq!(tok_calls.load(Ordering::SeqCst), 1);
        assert_eq!(modify_calls.load(Ordering::SeqCst), 1);

        stop.store(true, Ordering::SeqCst);
        api_srv.join().unwrap();
        tok_srv.join().unwrap();
    }

    #[test]
    fn w8_transfer_io_caches_runtime_and_client_and_falls_back_across_resolved_addrs() {
        let rt1 = tokio_rt().expect("shared tokio runtime should initialize");
        let rt2 = tokio_rt().expect("shared tokio runtime should be cached");
        assert!(std::ptr::eq(rt1, rt2));

        let c1 = shared_http_client().expect("shared reqwest client should initialize");
        let c2 = shared_http_client().expect("shared reqwest client should be cached");
        assert!(std::ptr::eq(c1, c2));

        let resolved = rt1
            .block_on(resolve_mail_host_addrs("127.0.0.1", 993, DNS_TIMEOUT))
            .expect("numeric loopback host should resolve");
        assert_eq!(resolved, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 993))]);

        let dns_err = rt1
            .block_on(resolve_mail_host_addrs(
                "nonexistent.invalid",
                993,
                Duration::from_nanos(1),
            ))
            .expect_err("tiny timeout or invalid host must fail closed");
        assert!(
            dns_err.contains("resolve") || dns_err.contains("Timed out"),
            "unexpected dns error: {dns_err}"
        );

        // Bind a dead port (dropped immediately) + a live loopback listener to verify multi-addr fallback.
        let dead_addr = {
            let dead = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            dead.local_addr().unwrap()
        };
        let live_listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let live_addr = live_listener.local_addr().unwrap();
        let accept_thread = std::thread::spawn(move || {
            let _ = live_listener.accept();
            let _ = live_listener.accept();
        });

        let addrs = [dead_addr, live_addr];
        let async_stream = rt1
            .block_on(connect_tcp_addrs_async(&addrs, Duration::from_secs(3)))
            .expect("async connect should fall back from dead addr to live addr");
        assert_eq!(async_stream.peer_addr().unwrap(), live_addr);
        drop(async_stream);

        let sync_stream = connect_tcp_addrs_sync(&addrs, Duration::from_secs(3))
            .expect("sync connect should fall back from dead addr to live addr");
        assert_eq!(sync_stream.peer_addr().unwrap(), live_addr);
        drop(sync_stream);

        accept_thread.join().unwrap();
    }

    #[test]
    fn p2_transfer_cache_updates_use_immediate_transactions_under_wal() {
        let host = TestHost::new("p2-immediate-wal-cache");
        let db_path = host.dir.join("mail.sqlite");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE folders (
                 account_id TEXT NOT NULL,
                 path TEXT NOT NULL,
                 name TEXT NOT NULL,
                 well_known TEXT,
                 provider_id TEXT,
                 uid_cursor INTEGER,
                 synced_at INTEGER,
                 initial_sync_done INTEGER,
                 PRIMARY KEY (account_id, path)
             );
             CREATE TABLE gmail_messages (
                 account_id TEXT NOT NULL,
                 provider_id TEXT NOT NULL,
                 local_uid INTEGER,
                 labels_json TEXT,
                 PRIMARY KEY (account_id, provider_id)
             );
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER,
                 uid_validity INTEGER,
                 unread INTEGER DEFAULT 0,
                 is_draft INTEGER DEFAULT 0
             );
             INSERT INTO folders VALUES ('acc1', 'Work', 'Work', NULL, 'Label_Work', 10, 1700000000, 1);
             INSERT INTO folders VALUES ('acc1', 'INBOX', 'Inbox', 'inbox', NULL, 20, 1700000000, 1);
             INSERT INTO folders VALUES ('acc1', 'Trash', 'Trash', 'trash', NULL, 30, 1700000000, 1);
             INSERT INTO gmail_messages VALUES ('acc1', 'gm-1', 10, '[\"Label_Work\",\"INBOX\"]');
             INSERT INTO messages VALUES ('m-gmail', 'acc1', 'Work', 10, 1, 0, 0);
             INSERT INTO messages VALUES ('m-imap', 'acc1', 'INBOX', 20, 1, 0, 0);",
        )
        .unwrap();
        drop(db);

        // Concurrent WAL writer during update_local_cache_after_gmail_unlabel.
        let (tx1, rx1) = std::sync::mpsc::channel();
        let db_path1 = db_path.clone();
        let w1 = std::thread::spawn(move || {
            let bg = Connection::open(&db_path1).unwrap();
            bg.execute_batch("BEGIN IMMEDIATE;").unwrap();
            tx1.send(()).unwrap();
            bg.execute(
                "UPDATE folders SET name = 'Work Updated' WHERE account_id = 'acc1' AND path = 'Work'",
                [],
            )
            .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            bg.execute_batch("COMMIT;").unwrap();
        });
        rx1.recv().unwrap();

        assert!(
            update_local_cache_after_gmail_unlabel(
                &host,
                "acc1",
                "m-gmail",
                "Work",
                "gm-1",
                "Label_Work",
            ),
            "IMMEDIATE gmail unlabel cache update should wait for concurrent WAL writer and succeed"
        );
        w1.join().unwrap();

        // Concurrent WAL writer during update_local_cache_after_imap_move (COPYUID omitted path).
        let (tx2, rx2) = std::sync::mpsc::channel();
        let db_path2 = db_path.clone();
        let w2 = std::thread::spawn(move || {
            let bg = Connection::open(&db_path2).unwrap();
            bg.execute_batch("BEGIN IMMEDIATE;").unwrap();
            tx2.send(()).unwrap();
            bg.execute(
                "UPDATE folders SET name = 'Inbox Updated' WHERE account_id = 'acc1' AND path = 'INBOX'",
                [],
            )
            .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            bg.execute_batch("COMMIT;").unwrap();
        });
        rx2.recv().unwrap();

        assert!(
            update_local_cache_after_imap_move(&host, "acc1", "m-imap", "INBOX", "Trash", None),
            "IMMEDIATE imap move cache update should wait for concurrent WAL writer and succeed"
        );
        w2.join().unwrap();

        let verify = Connection::open(&db_path).unwrap();
        let remaining_msgs: i64 = verify
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_msgs, 0);
        let labels_json: String = verify
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'acc1' AND provider_id = 'gm-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(labels_json, "[\"INBOX\"]");
        let trash_resync: (i64, Option<i64>, i64) = verify
            .query_row(
                "SELECT uid_cursor, synced_at, initial_sync_done FROM folders WHERE account_id = 'acc1' AND path = 'Trash'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(trash_resync, (0, None, 0));
    }
}
