#![forbid(unsafe_code)]

use crate::credential_commit::verify_profile_email;
use crate::discovery::{self, Found, Lookup, Mx, Srv};
use crate::oauth_google::{
    gate_account, generate_pkce_state_and_verifier, grant_for_preservation, has_purpose_scopes,
    load_google_client, missing_grant_message, scopes_for, select_secret_key, StoredGrantBlob,
    GOOGLE_CLIENT_LEASE, MICROSOFT_CLIENT_ID,
};
use crate::storage::{
    account_by_email, account_by_id, account_view, account_views, bare_address,
    check_regular_file_metadata, cleanup_submitted_draft, ensure_folder_sync_columns,
    ensure_gmail_sync_table, ensure_messages_sync_columns, fail, fail_redacted, fail_send,
    fail_with, file_sent_message_locally, folders_for, gmail_migration_blockers, list_from_cache,
    load_gmail_folder_sync_state, now_iso_utc, now_ms, ok, open_mail_db, random_hex,
    read_bounded_regular_file, reconcile_gmail_folder_sync, reconcile_imap_folder_list,
    record_unknown_delivery_recovery, save_gmail_folder_sync_state, set_auth_error,
    set_folder_provider_id, sha256_hex, table_columns, table_exists, upsert_account_and_folders,
    validate_outgoing_from, AccountRecord, FolderSpec, OutboxJournal, OutboxState,
    SentMessageLocal, SyncedMessage, UpsertAccountInput,
};
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;
use morrow_ipc_dispatcher::recipients::{
    parse_outgoing_recipients, OutgoingRecipient, MAX_OUTGOING_RECIPIENTS,
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_mail_client::gmail_sync::{
    finish_page as gmail_finish_page, needs_rebootstrap as gmail_needs_rebootstrap, PageCheckpoint,
};
use morrow_mail_client::imap::{search_error_code, uid_after};
use morrow_mail_client::oauth_flow::{
    acquire_oauth_refresh_lock, assert_microsoft_resource_scopes, assert_microsoft_token_usage,
    build_authorize_url, classify_token_error, exchange_loopback, refresh_loopback,
    validate_google_client_id, AuthorizeUrlRequest, ImapLoginRetry, LoopbackCallbackServer,
    Provider, Purpose, ResourceTarget, StoredOAuthGrant, TokenExchangeRequest,
};
use morrow_mail_client::provider::ErrorEvidence;
use morrow_mail_client::redacted_diag::SafeErrorCode;
use reqwest::redirect::Policy;
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use url::Url;

static OAUTH_GENERATION: AtomicU64 = AtomicU64::new(1);
static ONLINE_STATE: AtomicBool = AtomicBool::new(true);
static OAUTH_COMMITTED: LazyLock<Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

pub fn is_online() -> bool {
    ONLINE_STATE.load(Ordering::SeqCst)
}

pub fn set_online(online: bool) -> bool {
    ONLINE_STATE.store(online, Ordering::SeqCst);
    online
}

pub fn bump_oauth_generation() -> u64 {
    OAUTH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

pub fn current_oauth_generation() -> u64 {
    OAUTH_GENERATION.load(Ordering::SeqCst)
}

pub fn mark_oauth_committed(account_id: &str) {
    if let Ok(mut set) = OAUTH_COMMITTED.lock() {
        set.insert(account_id.to_owned());
    }
}

pub fn was_oauth_committed(account_id: &str) -> bool {
    OAUTH_COMMITTED
        .lock()
        .is_ok_and(|set| set.contains(account_id))
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestLoopbackEndpoints {
    pub token_port: Option<u16>,
    pub microsoft_token_port: Option<u16>,
    pub api_port: Option<u16>,
    pub gmail_port: Option<u16>,
    pub graph_port: Option<u16>,
    pub imap_port: Option<u16>,
    #[serde(default)]
    pub dest_imap_port: Option<u16>,
    pub smtp_port: Option<u16>,
    pub autoconfig_port: Option<u16>,
    #[serde(default)]
    pub auth_code: Option<String>,
    #[serde(default)]
    pub second_auth_code: Option<String>,
    #[serde(default)]
    pub oauth_cancel_after_bind: bool,
    pub now_ms: Option<i64>,
    #[serde(default)]
    pub sync_deadline_ms: Option<u64>,
    #[serde(default)]
    pub dkim_verify_port: Option<u16>,
    #[serde(default)]
    pub mx: BTreeMap<String, Vec<MxInput>>,
    #[serde(default)]
    pub srv: BTreeMap<String, Vec<SrvInput>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MxInput {
    pub exchange: String,
    pub priority: u16,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SrvInput {
    pub name: String,
    pub port: u16,
    pub priority: u16,
    pub weight: u16,
}

impl TestLoopbackEndpoints {
    pub fn from_env() -> Self {
        let Ok(raw) = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON") else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }
}

fn effective_now_ms(overrides: &TestLoopbackEndpoints) -> i64 {
    overrides.now_ms.unwrap_or_else(now_ms)
}

const HTTP_POOL_MAX_IDLE_PER_HOST: usize = 4;
const HTTP_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

static TLS_CONNECTOR: LazyLock<Result<tokio_rustls::TlsConnector, String>> =
    LazyLock::new(build_tls_connector);

fn tokio_rt() -> Result<tokio::runtime::Runtime, Value> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| fail("runtime", "Could not start network runtime."))
}

/// Scoped runtime + pooled `reqwest::Client` bound to an operation lifecycle.
/// Drops client handles and calls `shutdown_background()` on drop so Windows
/// process exit never hangs in `atexit` destructors on idle keep-alive sockets.
struct HttpSession {
    client: Option<reqwest::Client>,
    rt: Option<tokio::runtime::Runtime>,
}

impl HttpSession {
    fn new(timeout: Duration, redirect_policy: Policy, allow_pool: bool) -> Result<Self, Value> {
        let rt = tokio_rt()?;
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(redirect_policy)
            .pool_idle_timeout(HTTP_POOL_IDLE_TIMEOUT)
            .pool_max_idle_per_host(if allow_pool {
                HTTP_POOL_MAX_IDLE_PER_HOST
            } else {
                0
            })
            .build()
            .map_err(|_| fail("network", "HTTP client setup failed."))?;
        Ok(Self {
            client: Some(client),
            rt: Some(rt),
        })
    }

    fn client(&self) -> &reqwest::Client {
        self.client
            .as_ref()
            .expect("HttpSession client available before drop")
    }

    fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.rt
            .as_ref()
            .expect("HttpSession runtime available before drop")
            .block_on(fut)
    }
}

impl Drop for HttpSession {
    fn drop(&mut self) {
        drop(self.client.take());
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

fn build_tls_connector() -> Result<tokio_rustls::TlsConnector, String> {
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
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
}

fn tls_connector() -> Result<tokio_rustls::TlsConnector, String> {
    TLS_CONNECTOR.clone()
}

trait AsyncMailStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncMailStream for T {}

type MailReader = BufReader<tokio::io::ReadHalf<Box<dyn AsyncMailStream>>>;
type MailWriter = tokio::io::WriteHalf<Box<dyn AsyncMailStream>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MailProtocol {
    Imap,
    Smtp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MailTlsMode {
    Plaintext,
    ImplicitTls,
    StartTls,
}

fn mail_tls_mode(use_tls: bool, configured_port: u16, proto: MailProtocol) -> MailTlsMode {
    if !use_tls {
        return MailTlsMode::Plaintext;
    }
    match proto {
        MailProtocol::Smtp if matches!(configured_port, 587 | 25) => MailTlsMode::StartTls,
        MailProtocol::Imap if configured_port == 143 => MailTlsMode::StartTls,
        _ => MailTlsMode::ImplicitTls,
    }
}

#[cfg(test)]
type TestTlsOverride = Mutex<Option<(u16, Arc<rustls::ClientConfig>)>>;

#[cfg(test)]
static TEST_TLS_OVERRIDE: LazyLock<TestTlsOverride> = LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
fn test_tls_connector_for_port(port: u16) -> Option<tokio_rustls::TlsConnector> {
    let guard = TEST_TLS_OVERRIDE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .as_ref()
        .filter(|(p, _)| *p == port)
        .map(|(_, cfg)| tokio_rustls::TlsConnector::from(Arc::clone(cfg)))
}

#[cfg(not(test))]
fn test_tls_connector_for_port(_port: u16) -> Option<tokio_rustls::TlsConnector> {
    None
}

async fn open_tcp_stream(
    host: &str,
    effective_port: u16,
    is_loopback_test: bool,
) -> Result<TcpStream, String> {
    let addr = if is_loopback_test {
        SocketAddr::from((Ipv4Addr::LOCALHOST, effective_port))
    } else {
        (host, effective_port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut it| it.next())
            .ok_or_else(|| format!("Could not resolve mail server {host}."))?
    };
    tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr))
        .await
        .map_err(|_| "Timed out connecting to mail server.".to_owned())?
        .map_err(|_| "Could not connect to mail server.".to_owned())
}

async fn upgrade_tls_stream(
    tcp: TcpStream,
    host: &str,
    effective_port: u16,
    is_loopback_test: bool,
) -> Result<Box<dyn AsyncMailStream>, String> {
    let connector = if is_loopback_test {
        test_tls_connector_for_port(effective_port)
            .ok_or_else(|| "Mail server TLS connector unavailable for loopback.".to_owned())?
    } else {
        tls_connector()?
    };
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| "Invalid mail server hostname.".to_owned())?;
    let tls = tokio::time::timeout(Duration::from_secs(10), connector.connect(server_name, tcp))
        .await
        .map_err(|_| "Mail server TLS handshake timed out.".to_owned())?
        .map_err(|_| "Mail server TLS certificate verification failed.".to_owned())?;
    Ok(Box::new(tls))
}

pub(crate) const MAX_IMAP_PROTOCOL_LINE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_IMAP_FETCH_HEADER_LINE_BYTES: usize = 512 * 1024;
const MAX_IMAP_IDLE_LINES: usize = 1024;
const IMAP_IDLE_LINE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundedLineError {
    Io,
    Timeout,
    LineTooLong,
}

/// Cancel-safe bounded line reader using `fill_buf` + `consume`.
/// Partial bytes already read remain in `out` if cancelled by `tokio::select!`.
pub(crate) async fn read_bounded_line_bytes<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<bool, BoundedLineError> {
    loop {
        if out.len() > max_bytes {
            return Err(BoundedLineError::LineTooLong);
        }
        let available = reader.fill_buf().await.map_err(|_| BoundedLineError::Io)?;
        if available.is_empty() {
            return Ok(!out.is_empty());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if out.len().saturating_add(take) > max_bytes {
                let consume_len = max_bytes.saturating_sub(out.len()).min(take);
                reader.consume(consume_len);
                return Err(BoundedLineError::LineTooLong);
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(true);
        }
        let avail_len = available.len();
        if out.len().saturating_add(avail_len) > max_bytes {
            let consume_len = max_bytes.saturating_sub(out.len());
            reader.consume(consume_len);
            return Err(BoundedLineError::LineTooLong);
        }
        out.extend_from_slice(available);
        reader.consume(avail_len);
    }
}

pub(crate) async fn read_bounded_line_bytes_timeout<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    timeout: Duration,
    max_bytes: usize,
    timeout_msg: &str,
    io_msg: &str,
    too_long_msg: &str,
) -> Result<bool, String> {
    out.clear();
    match tokio::time::timeout(timeout, read_bounded_line_bytes(reader, out, max_bytes)).await {
        Err(_) => Err(timeout_msg.to_owned()),
        Ok(Err(BoundedLineError::Io)) => Err(io_msg.to_owned()),
        Ok(Err(BoundedLineError::Timeout)) => Err(timeout_msg.to_owned()),
        Ok(Err(BoundedLineError::LineTooLong)) => Err(too_long_msg.to_owned()),
        Ok(Ok(got)) => Ok(got),
    }
}

pub(crate) async fn read_bounded_line_timeout<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    timeout: Duration,
    max_bytes: usize,
    timeout_msg: &str,
    io_msg: &str,
    too_long_msg: &str,
) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let got = read_bounded_line_bytes_timeout(
        reader,
        &mut buf,
        timeout,
        max_bytes,
        timeout_msg,
        io_msg,
        too_long_msg,
    )
    .await?;
    if !got {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

async fn read_bounded_line_idle<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
    line_timeout: Duration,
) -> Result<bool, BoundedLineError> {
    let mut line_deadline: Option<tokio::time::Instant> = None;
    loop {
        if out.len() > max_bytes {
            return Err(BoundedLineError::LineTooLong);
        }
        if !out.is_empty() && line_deadline.is_none() {
            line_deadline = Some(tokio::time::Instant::now() + line_timeout);
        }
        let available = match line_deadline {
            Some(dl) => match tokio::time::timeout_at(dl, reader.fill_buf()).await {
                Ok(res) => res.map_err(|_| BoundedLineError::Io)?,
                Err(_) => return Err(BoundedLineError::Timeout),
            },
            None => reader.fill_buf().await.map_err(|_| BoundedLineError::Io)?,
        };
        if available.is_empty() {
            return Ok(!out.is_empty());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if out.len().saturating_add(take) > max_bytes {
                let consume_len = max_bytes.saturating_sub(out.len()).min(take);
                reader.consume(consume_len);
                return Err(BoundedLineError::LineTooLong);
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(true);
        }
        let avail_len = available.len();
        if out.len().saturating_add(avail_len) > max_bytes {
            let consume_len = max_bytes.saturating_sub(out.len());
            reader.consume(consume_len);
            return Err(BoundedLineError::LineTooLong);
        }
        out.extend_from_slice(available);
        reader.consume(avail_len);
    }
}

fn is_imap_untagged_ok(line: &str) -> bool {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let Some(rest) = trimmed.strip_prefix('*') else {
        return false;
    };
    let rest = rest.trim_start();
    rest.get(..2)
        .is_some_and(|kw| kw.eq_ignore_ascii_case("OK"))
        && rest
            .as_bytes()
            .get(2)
            .is_none_or(|&b| b == b' ' || b == b'\t' || b == b'[')
}

async fn connect_imap_stream(
    host: &str,
    effective_port: u16,
    configured_port: u16,
    use_tls: bool,
    is_loopback_test: bool,
) -> Result<(MailReader, MailWriter, Vec<String>), String> {
    let mode = mail_tls_mode(use_tls, configured_port, MailProtocol::Imap);
    let run_tls = mode != MailTlsMode::Plaintext
        && (!is_loopback_test || test_tls_connector_for_port(effective_port).is_some());
    let tcp = open_tcp_stream(host, effective_port, is_loopback_test).await?;

    if !run_tls || mode == MailTlsMode::ImplicitTls {
        let boxed: Box<dyn AsyncMailStream> = if run_tls {
            upgrade_tls_stream(tcp, host, effective_port, is_loopback_test).await?
        } else {
            Box::new(tcp)
        };
        let (rd, wr) = tokio::io::split(boxed);
        let mut reader = BufReader::new(rd);
        let greeting = read_bounded_line_timeout(
            &mut reader,
            Duration::from_secs(10),
            MAX_IMAP_PROTOCOL_LINE_BYTES,
            "IMAP greeting timed out.",
            "IMAP greeting failed.",
            "IMAP greeting exceeded size limit.",
        )
        .await?
        .ok_or_else(|| "IMAP greeting failed.".to_owned())?;
        if !is_imap_untagged_ok(&greeting) {
            return Err("IMAP server did not greet with OK.".to_owned());
        }
        let caps = extract_imap_capabilities(&[greeting]);
        return Ok((reader, wr, caps));
    }

    // Explicit STARTTLS (port 143): read greeting, check STARTTLS capability, upgrade via TLS, never downgrade.
    let (rd, mut wr) = tokio::io::split(tcp);
    let mut reader = BufReader::new(rd);
    let greeting = read_bounded_line_timeout(
        &mut reader,
        Duration::from_secs(10),
        MAX_IMAP_PROTOCOL_LINE_BYTES,
        "IMAP greeting timed out.",
        "IMAP greeting failed.",
        "IMAP greeting exceeded size limit.",
    )
    .await?
    .ok_or_else(|| "IMAP greeting failed.".to_owned())?;
    if !is_imap_untagged_ok(&greeting) {
        return Err("IMAP server did not greet with OK.".to_owned());
    }
    let mut caps = extract_imap_capabilities(&[greeting]);
    if !caps.iter().any(|c| c.eq_ignore_ascii_case("STARTTLS")) {
        wr.write_all(b"S001 CAPABILITY\r\n")
            .await
            .map_err(|_| "IMAP CAPABILITY before STARTTLS failed.".to_owned())?;
        wr.flush()
            .await
            .map_err(|_| "IMAP CAPABILITY before STARTTLS failed.".to_owned())?;
        let (cap_ok, cap_line, cap_lines) = read_imap_tagged_bounded(&mut reader, "S001").await?;
        if cap_ok {
            caps.extend(extract_imap_capabilities(&[cap_line]));
            caps.extend(extract_imap_capabilities(&cap_lines));
        }
        if !caps.iter().any(|c| c.eq_ignore_ascii_case("STARTTLS")) {
            return Err("IMAP server does not support STARTTLS; refusing plaintext.".to_owned());
        }
    }
    wr.write_all(b"S002 STARTTLS\r\n")
        .await
        .map_err(|_| "IMAP STARTTLS failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "IMAP STARTTLS failed.".to_owned())?;
    let (start_ok, _, _) = read_imap_tagged_bounded(&mut reader, "S002").await?;
    if !start_ok {
        return Err("IMAP server rejected STARTTLS upgrade.".to_owned());
    }
    if !reader.buffer().is_empty() {
        return Err("IMAP server sent unexpected plaintext data after STARTTLS.".to_owned());
    }
    let raw_tcp = reader.into_inner().unsplit(wr);
    let tls_stream = upgrade_tls_stream(raw_tcp, host, effective_port, is_loopback_test).await?;
    let (rd_tls, mut wr_tls) = tokio::io::split(tls_stream);
    let mut reader_tls = BufReader::new(rd_tls);
    wr_tls
        .write_all(b"S003 CAPABILITY\r\n")
        .await
        .map_err(|_| "IMAP CAPABILITY after STARTTLS failed.".to_owned())?;
    wr_tls
        .flush()
        .await
        .map_err(|_| "IMAP CAPABILITY after STARTTLS failed.".to_owned())?;
    let (post_ok, post_line, post_lines) =
        read_imap_tagged_bounded(&mut reader_tls, "S003").await?;
    let mut post_caps = Vec::new();
    if post_ok {
        post_caps.extend(extract_imap_capabilities(&[post_line]));
        post_caps.extend(extract_imap_capabilities(&post_lines));
    }
    Ok((reader_tls, wr_tls, post_caps))
}

async fn connect_smtp_stream(
    host: &str,
    effective_port: u16,
    configured_port: u16,
    use_tls: bool,
    is_loopback_test: bool,
) -> Result<(MailReader, MailWriter), String> {
    let mode = mail_tls_mode(use_tls, configured_port, MailProtocol::Smtp);
    let run_tls = mode != MailTlsMode::Plaintext
        && (!is_loopback_test || test_tls_connector_for_port(effective_port).is_some());
    let tcp = open_tcp_stream(host, effective_port, is_loopback_test).await?;

    if !run_tls || mode == MailTlsMode::ImplicitTls {
        let boxed: Box<dyn AsyncMailStream> = if run_tls {
            upgrade_tls_stream(tcp, host, effective_port, is_loopback_test).await?
        } else {
            Box::new(tcp)
        };
        let (rd, wr) = tokio::io::split(boxed);
        let mut reader = BufReader::new(rd);
        if read_smtp_reply_async(&mut reader)
            .await
            .is_none_or(|(c, _)| c != 220)
        {
            return Err("SMTP server greeting failed.".to_owned());
        }
        return Ok((reader, wr));
    }

    // Explicit STARTTLS (port 587 / 25): greet, EHLO, verify STARTTLS, upgrade via TLS, never downgrade.
    let (rd, mut wr) = tokio::io::split(tcp);
    let mut reader = BufReader::new(rd);
    if read_smtp_reply_async(&mut reader)
        .await
        .is_none_or(|(c, _)| c != 220)
    {
        return Err("SMTP server greeting failed.".to_owned());
    }
    wr.write_all(b"EHLO morrow.local\r\n")
        .await
        .map_err(|_| "SMTP EHLO before STARTTLS failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "SMTP EHLO before STARTTLS failed.".to_owned())?;
    let Some((ehlo_code, ehlo_lines)) = read_smtp_reply_lines_async(&mut reader).await else {
        return Err("SMTP EHLO before STARTTLS failed.".to_owned());
    };
    if ehlo_code != 250 {
        return Err("SMTP EHLO before STARTTLS rejected.".to_owned());
    }
    let has_starttls = ehlo_lines.iter().any(|line| {
        line.split_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case("STARTTLS"))
    });
    if !has_starttls {
        return Err("SMTP server does not advertise STARTTLS; refusing plaintext.".to_owned());
    }
    wr.write_all(b"STARTTLS\r\n")
        .await
        .map_err(|_| "SMTP STARTTLS command failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "SMTP STARTTLS command failed.".to_owned())?;
    if read_smtp_reply_async(&mut reader)
        .await
        .is_none_or(|(c, _)| c != 220)
    {
        return Err("SMTP server rejected STARTTLS upgrade.".to_owned());
    }
    if !reader.buffer().is_empty() {
        return Err("SMTP server sent unexpected plaintext data after STARTTLS.".to_owned());
    }
    let raw_tcp = reader.into_inner().unsplit(wr);
    let tls_stream = upgrade_tls_stream(raw_tcp, host, effective_port, is_loopback_test).await?;
    let (rd_tls, wr_tls) = tokio::io::split(tls_stream);
    Ok((BufReader::new(rd_tls), wr_tls))
}

const MAX_AUTOCONFIG_REDIRECTS: usize = 4;

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    !v4.is_private()
        && !v4.is_loopback()
        && !v4.is_link_local()
        && !v4.is_broadcast()
        && !v4.is_documentation()
        && !v4.is_unspecified()
        && !v4.is_multicast()
        && octets[0] != 0
        && !(octets[0] == 100 && (octets[1] & 0xc0) == 64)
        && !(octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        && !(octets[0] == 198 && (octets[1] & 0xfe) == 18)
        && octets[0] < 240
}

fn is_public_autoconfig_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            let segs = v6.segments();
            if segs[0..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
                let v4 = Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    segs[6] as u8,
                    (segs[7] >> 8) as u8,
                    segs[7] as u8,
                );
                return is_public_ipv4(v4);
            }
            if segs[0] == 0x2002 {
                let v4 = Ipv4Addr::new(
                    (segs[1] >> 8) as u8,
                    segs[1] as u8,
                    (segs[2] >> 8) as u8,
                    segs[2] as u8,
                );
                if !is_public_ipv4(v4) {
                    return false;
                }
            }
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !v6.is_unique_local()
                && !v6.is_unicast_link_local()
                && (segs[0] & 0xffc0) != 0xfec0
                && !(segs[0] == 0x2001 && segs[1] == 0x0db8)
                && !(segs[0] == 0x2001 && segs[1] == 0)
                && !(segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0)
        }
    }
}

fn validate_autoconfig_hop_url_with_resolver<F>(
    raw_url: &str,
    mut resolve_ips: F,
) -> Option<(Url, String, Vec<SocketAddr>)>
where
    F: FnMut(&str, u16) -> Option<Vec<SocketAddr>>,
{
    let mut url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let raw_host = url.host_str()?;
    let host = discovery::public_host(raw_host)?;
    url.set_host(Some(&host)).ok()?;
    if host.ends_with(".internal")
        || host.ends_with(".localdomain")
        || host.ends_with(".home.arpa")
        || !host
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().any(|b| b.is_ascii_alphabetic()))
    {
        return None;
    }
    let port = url.port_or_known_default()?;
    let addrs = resolve_ips(&host, port)?;
    if addrs.is_empty() || !addrs.iter().all(|addr| is_public_autoconfig_ip(addr.ip())) {
        return None;
    }
    Some((url, host, addrs))
}

struct LiveLookup {
    overrides: TestLoopbackEndpoints,
}

impl Lookup for LiveLookup {
    fn mx(&mut self, domain: &str, _timeout_ms: u64) -> Vec<Mx> {
        self.overrides
            .mx
            .get(domain)
            .map(|rows| {
                rows.iter()
                    .map(|r| Mx {
                        exchange: r.exchange.clone(),
                        priority: r.priority,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn xml(&mut self, raw_url: &str, timeout_ms: u64) -> Option<(String, String)> {
        let rt = tokio_rt().ok()?;
        struct RtShutdown(Option<tokio::runtime::Runtime>);
        impl Drop for RtShutdown {
            fn drop(&mut self) {
                if let Some(rt) = self.0.take() {
                    rt.shutdown_background();
                }
            }
        }
        let rt_guard = RtShutdown(Some(rt));
        let rt_ref = rt_guard.0.as_ref()?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        let mut current_url_str = raw_url.to_owned();

        for hop in 0..=MAX_AUTOCONFIG_REDIRECTS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (validated_url, wire_url, pinned_host, pinned_addrs) =
                if let Some(port) = self.overrides.autoconfig_port {
                    let (parsed, _host, _addrs) =
                        validate_autoconfig_hop_url_with_resolver(&current_url_str, |_h, p| {
                            Some(vec![SocketAddr::from((Ipv4Addr::new(93, 184, 216, 34), p))])
                        })?;
                    let pq = match parsed.query() {
                        Some(q) => format!("{}?{q}", parsed.path()),
                        None => parsed.path().to_owned(),
                    };
                    let wire = format!("http://127.0.0.1:{port}{pq}");
                    (parsed, wire, None, Vec::new())
                } else {
                    let (parsed, host, addrs) =
                        validate_autoconfig_hop_url_with_resolver(&current_url_str, |h, p| {
                            (h, p).to_socket_addrs().ok().map(|it| it.collect())
                        })?;
                    let wire = parsed.to_string();
                    (parsed, wire, Some(host), addrs)
                };

            let mut builder = reqwest::Client::builder()
                .timeout(remaining)
                .redirect(Policy::none())
                .pool_idle_timeout(HTTP_POOL_IDLE_TIMEOUT)
                .pool_max_idle_per_host(0);
            if let Some(ref host) = pinned_host {
                builder = builder.resolve_to_addrs(host, &pinned_addrs);
            }
            let client = builder.build().ok()?;
            enum HopOutcome {
                Redirect(String),
                Body(String),
                Failed,
            }
            let outcome = rt_ref.block_on(async {
                let Ok(resp) = client
                    .get(&wire_url)
                    .header("accept", "application/xml, text/xml")
                    .send()
                    .await
                else {
                    return HopOutcome::Failed;
                };
                if resp.status().is_redirection() {
                    let Some(loc) = resp
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                    else {
                        return HopOutcome::Failed;
                    };
                    return HopOutcome::Redirect(loc.to_owned());
                }
                if !resp.status().is_success() {
                    return HopOutcome::Failed;
                }
                match read_bounded_text(resp, MAX_HTTP_BODY_BYTES).await {
                    Ok(body) => HopOutcome::Body(body),
                    Err(_) => HopOutcome::Failed,
                }
            });
            match outcome {
                HopOutcome::Body(body) => return Some((validated_url.to_string(), body)),
                HopOutcome::Redirect(loc) => {
                    if hop == MAX_AUTOCONFIG_REDIRECTS {
                        return None;
                    }
                    let next = validated_url.join(&loc).ok()?;
                    current_url_str = next.to_string();
                }
                HopOutcome::Failed => return None,
            }
        }
        None
    }

    fn srv(&mut self, name: &str, _timeout_ms: u64) -> Vec<Srv> {
        self.overrides
            .srv
            .get(name)
            .map(|rows| {
                rows.iter()
                    .map(|r| Srv {
                        name: r.name.clone(),
                        port: r.port,
                        priority: r.priority,
                        weight: r.weight,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_OAUTH_IMPORT_BYTES: usize = 65_536;

async fn read_bounded_text(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, &'static str> {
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
    Ok(String::from_utf8_lossy(&out).into_owned())
}

pub fn discover_mail(payload: &Value) -> Value {
    let email = payload["email"].as_str().unwrap_or("");
    let overrides = TestLoopbackEndpoints::from_env();
    let mut lookup = LiveLookup { overrides };
    let found = discovery::discover(email, &mut lookup);
    let data = match found {
        None => Value::Null,
        Some(Found::Known(profile)) => json!({ "source": "known", "profile": profile }),
        Some(Found::Mx(profile)) => json!({ "source": "mx", "profile": profile }),
        Some(Found::Autoconfig(servers)) => {
            json!({ "source": "autoconfig", "imap": servers.imap, "smtp": servers.smtp })
        }
        Some(Found::Srv(servers)) => {
            json!({ "source": "srv", "imap": servers.imap, "smtp": servers.smtp })
        }
    };
    ok(data)
}

#[derive(Debug, Clone, Copy)]
struct Endpoints {
    imap_host: &'static str,
    imap_port: u16,
    imap_tls: bool,
    smtp_host: &'static str,
    smtp_port: u16,
    smtp_tls: bool,
}

fn preset_endpoints(profile: &str) -> Option<Endpoints> {
    Some(match profile {
        "gmail" => Endpoints {
            imap_host: "imap.gmail.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.gmail.com",
            smtp_port: 465,
            smtp_tls: true,
        },
        "icloud" => Endpoints {
            imap_host: "imap.mail.me.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.mail.me.com",
            smtp_port: 587,
            smtp_tls: true,
        },
        "yahoo" => Endpoints {
            imap_host: "imap.mail.yahoo.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.mail.yahoo.com",
            smtp_port: 465,
            smtp_tls: true,
        },
        "yahoo_jp" => Endpoints {
            imap_host: "imap.mail.yahoo.co.jp",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.mail.yahoo.co.jp",
            smtp_port: 465,
            smtp_tls: true,
        },
        "outlook" => Endpoints {
            imap_host: "outlook.office365.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.office365.com",
            smtp_port: 587,
            smtp_tls: true,
        },
        "fastmail" => Endpoints {
            imap_host: "imap.fastmail.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.fastmail.com",
            smtp_port: 465,
            smtp_tls: true,
        },
        "qq" => Endpoints {
            imap_host: "imap.qq.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.qq.com",
            smtp_port: 465,
            smtp_tls: true,
        },
        "naver" => Endpoints {
            imap_host: "imap.naver.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.naver.com",
            smtp_port: 587,
            smtp_tls: true,
        },
        "daum" | "hanmail" => Endpoints {
            imap_host: "imap.daum.net",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.daum.net",
            smtp_port: 465,
            smtp_tls: true,
        },
        "kakao" => Endpoints {
            imap_host: "imap.kakao.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.kakao.com",
            smtp_port: 465,
            smtp_tls: true,
        },
        "aol" => Endpoints {
            imap_host: "imap.aol.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.aol.com",
            smtp_port: 465,
            smtp_tls: true,
        },
        "zoho" => Endpoints {
            imap_host: "imap.zoho.com",
            imap_port: 993,
            imap_tls: true,
            smtp_host: "smtp.zoho.com",
            smtp_port: 465,
            smtp_tls: true,
        },
        _ => return None,
    })
}

fn parse_custom_endpoint(val: &Value, default_port: u16) -> Option<(String, u16, bool)> {
    let host = val["host"].as_str()?.trim();
    if host.is_empty() || host.contains(['\r', '\n', '\0']) {
        return None;
    }
    let port = val["port"].as_u64().unwrap_or(u64::from(default_port));
    if !(1..=65535).contains(&port) {
        return None;
    }
    let tls = val["tls"].as_bool() != Some(false);
    Some((host.to_owned(), port as u16, tls))
}

fn infer_well_known_folder(name: &str, attrs: &str) -> Option<String> {
    let upper_attrs = attrs.to_ascii_uppercase();
    if upper_attrs.contains("\\INBOX") || name.eq_ignore_ascii_case("INBOX") {
        return Some("inbox".to_owned());
    }
    if upper_attrs.contains("\\SENT")
        || name.eq_ignore_ascii_case("Sent")
        || name.eq_ignore_ascii_case("Sent Items")
    {
        return Some("sentitems".to_owned());
    }
    if upper_attrs.contains("\\DRAFTS") || name.eq_ignore_ascii_case("Drafts") {
        return Some("drafts".to_owned());
    }
    if upper_attrs.contains("\\TRASH")
        || name.eq_ignore_ascii_case("Trash")
        || name.eq_ignore_ascii_case("Deleted Items")
        || name.eq_ignore_ascii_case("Deleted")
    {
        return Some("deleteditems".to_owned());
    }
    if upper_attrs
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .any(|a| a == "\\JUNK" || a == "\\SPAM")
        || name.eq_ignore_ascii_case("Junk")
        || name.eq_ignore_ascii_case("Spam")
        || name.eq_ignore_ascii_case("Junk Email")
        || name.eq_ignore_ascii_case("Junk E-mail")
        || name.eq_ignore_ascii_case("Bulk Mail")
        || name.eq_ignore_ascii_case("[Gmail]/Spam")
    {
        return Some("junkemail".to_owned());
    }
    if upper_attrs.contains("\\ARCHIVE")
        || upper_attrs.contains("\\ALL")
        || name.eq_ignore_ascii_case("Archive")
    {
        return Some("archive".to_owned());
    }
    None
}

fn unquote_imap_mailbox(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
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
    } else {
        trimmed.to_owned()
    }
}

fn parse_imap_list_line(line: &str) -> Option<(String, String, Option<String>)> {
    // Format: * LIST (\HasNoChildren) "/" "INBOX"  or  * LIST () "/" INBOX
    let rest = if line
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("* LIST "))
    {
        &line[7..]
    } else {
        return None;
    };
    let attr_start = rest.find('(')?;
    let attr_end = rest[attr_start + 1..].find(')')? + attr_start + 1;
    let attrs = rest[attr_start + 1..attr_end].to_owned();
    if attrs
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .any(|a| a.eq_ignore_ascii_case("\\Noselect") || a.eq_ignore_ascii_case("\\NonExistent"))
    {
        return None;
    }
    let after_attrs = rest[attr_end + 1..].trim_start();
    let (delim, after_delim) = if let Some(q) = after_attrs.strip_prefix('"') {
        let mut end_idx = None;
        let mut escaped = false;
        for (idx, ch) in q.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                end_idx = Some(idx);
                break;
            }
        }
        let end = end_idx?;
        let raw_delim = q[..end].replace("\\\\", "\\").replace("\\\"", "\"");
        (raw_delim, q[end + 1..].trim_start())
    } else if after_attrs
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("NIL"))
    {
        ("/".to_owned(), after_attrs[3..].trim_start())
    } else {
        return None;
    };
    let mailbox = unquote_imap_mailbox(after_delim);
    if mailbox.is_empty() {
        return None;
    }
    let well_known = infer_well_known_folder(&mailbox, &attrs);
    Some((mailbox, delim, well_known))
}

fn build_folder_specs_from_list(list_lines: &[String]) -> (String, Vec<FolderSpec>) {
    let mut delimiter = "/".to_owned();
    let mut folders = Vec::new();
    for line in list_lines {
        if let Some((path, delim, well_known)) = parse_imap_list_line(line) {
            if !delim.is_empty() {
                delimiter = delim;
            }
            let name = if path.eq_ignore_ascii_case("INBOX") {
                "Inbox".to_owned()
            } else {
                path.rsplit(&delimiter).next().unwrap_or(&path).to_owned()
            };
            folders.push((path, name, well_known, None));
        }
    }
    (delimiter, folders)
}

fn parse_imap_tagged_status(trimmed: &str, tag: &str) -> Option<bool> {
    let head = trimmed.get(..tag.len())?;
    if !head.eq_ignore_ascii_case(tag) || trimmed.as_bytes().get(tag.len()) != Some(&b' ') {
        return None;
    }
    let after_tag = trimmed.get(tag.len() + 1..)?;
    let is_ok = after_tag
        .get(..2)
        .is_some_and(|s| s.eq_ignore_ascii_case("OK"))
        && after_tag
            .as_bytes()
            .get(2)
            .is_none_or(|&b| b == b' ' || b == b'\t' || b == b'[');
    Some(is_ok)
}

async fn read_imap_tagged<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    for _ in 0..512 {
        let Some(line) = read_bounded_line_timeout(
            reader,
            Duration::from_secs(10),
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
        if total_bytes > MAX_IMAP_RESPONSE_BYTES {
            return Err("IMAP response exceeded size limit.".to_owned());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
        if let Some(ok) = parse_imap_tagged_status(&trimmed, tag) {
            if !ok {
                return Err("IMAP server rejected the request.".to_owned());
            }
            lines.push(trimmed);
            return Ok(lines);
        }
        lines.push(trimmed);
    }
    Err("IMAP response exceeded line limit.".to_owned())
}

fn xoauth2_sasl_base64(user: &str, access_token: &str) -> String {
    let raw = format!("user={user}\x01auth=Bearer {access_token}\x01\x01");
    BASE64_STD.encode(raw.as_bytes())
}

fn plain_sasl_base64(user: &str, secret: &str) -> String {
    let raw = format!("\0{user}\0{secret}");
    BASE64_STD.encode(raw.as_bytes())
}

async fn imap_list_with_auth(
    host: &str,
    effective_port: u16,
    configured_port: u16,
    tls: bool,
    is_loopback: bool,
    auth_cmd: &str,
    auth_err_msg: &str,
) -> Result<(String, Vec<FolderSpec>), String> {
    let (mut reader, mut wr, _caps) =
        connect_imap_stream(host, effective_port, configured_port, tls, is_loopback).await?;
    authenticate_imap_session(&mut reader, &mut wr, auth_cmd)
        .await
        .map_err(|_| auth_err_msg.to_owned())?;

    wr.write_all(b"A002 LIST \"\" \"*\"\r\n")
        .await
        .map_err(|_| "IMAP LIST failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "IMAP LIST flush failed.".to_owned())?;
    let list_lines = read_imap_tagged(&mut reader, "A002").await?;

    let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
    let _ = wr.flush().await;

    let (delimiter, mut folders) = build_folder_specs_from_list(&list_lines);
    if folders.is_empty() {
        folders.push(("INBOX".into(), "Inbox".into(), Some("inbox".into()), None));
    }
    Ok((delimiter, folders))
}

async fn imap_verify_and_list(
    host: &str,
    effective_port: u16,
    configured_port: u16,
    tls: bool,
    is_loopback: bool,
    username: &str,
    password: &str,
) -> Result<(String, Vec<FolderSpec>), String> {
    if has_imap_control_chars(username) || has_imap_control_chars(password) {
        return Err("Credentials contain unsupported line breaks.".to_owned());
    }
    let login_cmd = format!(
        "A001 LOGIN \"{}\" \"{}\"\r\n",
        escape_imap_quoted(username),
        escape_imap_quoted(password)
    );
    imap_list_with_auth(
        host,
        effective_port,
        configured_port,
        tls,
        is_loopback,
        &login_cmd,
        "Mail server rejected the password or username.",
    )
    .await
}

async fn imap_xoauth2_list(
    host: &str,
    effective_port: u16,
    configured_port: u16,
    tls: bool,
    is_loopback: bool,
    username: &str,
    access_token: &str,
) -> Result<(String, Vec<FolderSpec>), String> {
    if has_imap_control_chars(username) || has_imap_control_chars(access_token) {
        return Err("Credentials contain unsupported control characters.".to_owned());
    }
    let xoauth2 = xoauth2_sasl_base64(username, access_token);
    let auth_cmd = format!("A001 AUTHENTICATE XOAUTH2 {xoauth2}\r\n");
    imap_list_with_auth(
        host,
        effective_port,
        configured_port,
        tls,
        is_loopback,
        &auth_cmd,
        "IMAP XOAUTH2 authentication failed.",
    )
    .await
}

async fn read_smtp_reply_lines_async<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Option<(u16, Vec<String>)> {
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    for _ in 0..512 {
        let line = read_bounded_line_timeout(
            reader,
            Duration::from_secs(10),
            MAX_IMAP_PROTOCOL_LINE_BYTES,
            "SMTP timeout",
            "SMTP IO error",
            "SMTP line too long",
        )
        .await
        .ok()??;
        total_bytes = total_bytes.saturating_add(line.len());
        if total_bytes > MAX_IMAP_RESPONSE_BYTES {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let code_str = trimmed.get(..3)?;
        if !code_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let code = code_str.parse::<u16>().ok()?;
        let sep = match trimmed.as_bytes().get(3).copied() {
            None => None,
            Some(b' ') => Some(b' '),
            Some(b'-') => Some(b'-'),
            Some(_) => return None,
        };
        let text = if sep.is_some() {
            trimmed.get(4..)?.trim_start().to_owned()
        } else {
            String::new()
        };
        lines.push(text);
        if sep != Some(b'-') {
            return Some((code, lines));
        }
    }
    None
}

async fn read_smtp_reply_async<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Option<(u16, String)> {
    let (code, lines) = read_smtp_reply_lines_async(reader).await?;
    Some((code, lines.into_iter().last().unwrap_or_default()))
}

async fn smtp_verify(
    host: &str,
    effective_port: u16,
    configured_port: u16,
    tls: bool,
    is_loopback: bool,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let (mut reader, mut wr) =
        connect_smtp_stream(host, effective_port, configured_port, tls, is_loopback).await?;
    wr.write_all(b"EHLO morrow.local\r\n")
        .await
        .map_err(|_| "SMTP EHLO failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "SMTP EHLO flush failed.".to_owned())?;
    if read_smtp_reply_async(&mut reader)
        .await
        .is_none_or(|(c, _)| c != 250)
    {
        return Err("SMTP EHLO rejected.".to_owned());
    }
    let auth_line = format!("AUTH PLAIN {}\r\n", plain_sasl_base64(username, password));
    wr.write_all(auth_line.as_bytes())
        .await
        .map_err(|_| "SMTP auth failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "SMTP auth flush failed.".to_owned())?;
    if read_smtp_reply_async(&mut reader)
        .await
        .is_none_or(|(c, _)| c != 235)
    {
        return Err("SMTP server rejected the password.".to_owned());
    }
    let _ = wr.write_all(b"QUIT\r\n").await;
    let _ = wr.flush().await;
    Ok(())
}

pub fn connect_imap_smtp(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let mut db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let email = payload["email"].as_str().unwrap_or("").trim().to_owned();
    if !email.contains('@') {
        return fail("invalid", "Enter the email address for this account.");
    }
    let password = payload["password"].as_str().unwrap_or("").to_owned();
    if password.is_empty() {
        return fail("invalid", "Enter the password or app password.");
    }
    let expected_id = payload["expectedAccountId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let selected = match expected_id.as_deref() {
        Some(eid) => account_by_id(&db, eid),
        None => account_by_email(&db, &email),
    };
    if expected_id.is_some()
        && selected
            .as_ref()
            .is_none_or(|row| !row.email.eq_ignore_ascii_case(&email))
    {
        return fail(
            "account_mismatch",
            "Reconnect must use the selected mailbox address. Cached work is unchanged.",
        );
    }
    let reconnect_created_at = selected.as_ref().map(|r| (r.id.clone(), r.created_at));

    let raw_profile = payload["profile"].as_str().unwrap_or("custom").trim();
    let profile = if raw_profile.is_empty() || raw_profile == "auto" {
        discovery::profile_for_email(&email).unwrap_or("custom")
    } else {
        raw_profile
    };
    let username = payload["username"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&email)
        .to_owned();

    let (imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls) = if profile == "custom" {
        let Some(imap) = parse_custom_endpoint(&payload["custom"]["imap"], 993) else {
            return fail("invalid", "Enter the IMAP and SMTP server addresses.");
        };
        let Some(smtp) = parse_custom_endpoint(&payload["custom"]["smtp"], 465) else {
            return fail("invalid", "Enter the IMAP and SMTP server addresses.");
        };
        (imap.0, imap.1, imap.2, smtp.0, smtp.1, smtp.2)
    } else if let Some(ep) = preset_endpoints(profile) {
        (
            ep.imap_host.to_owned(),
            ep.imap_port,
            ep.imap_tls,
            ep.smtp_host.to_owned(),
            ep.smtp_port,
            ep.smtp_tls,
        )
    } else {
        return fail(
            "invalid",
            "This provider needs the Custom IMAP / SMTP card so you can enter its servers.",
        );
    };

    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback_imap = overrides.imap_port.is_some() || imap_host == "127.0.0.1";
    let eff_imap_port = overrides.imap_port.unwrap_or(imap_port);
    let is_loopback_smtp = overrides.smtp_port.is_some() || smtp_host == "127.0.0.1";
    let eff_smtp_port = overrides.smtp_port.unwrap_or(smtp_port);

    let rt = match tokio_rt() {
        Ok(r) => r,
        Err(e) => return e,
    };
    let (delimiter, folders) = match rt.block_on(imap_verify_and_list(
        &imap_host,
        eff_imap_port,
        imap_port,
        imap_tls,
        is_loopback_imap,
        &username,
        &password,
    )) {
        Ok(v) => v,
        Err(msg) => return fail("auth", &msg),
    };

    if let Some((ref rid, created_at)) = reconnect_created_at {
        if account_by_id(&db, rid).is_none_or(|r| r.created_at != created_at) {
            return fail(
                "account_removed",
                "This mailbox was removed while reconnecting. Existing accounts are unchanged.",
            );
        }
    }

    if let Err(msg) = rt.block_on(smtp_verify(
        &smtp_host,
        eff_smtp_port,
        smtp_port,
        smtp_tls,
        is_loopback_smtp,
        &username,
        &password,
    )) {
        return fail("auth", &msg);
    }

    if let Some((ref rid, created_at)) = reconnect_created_at {
        if account_by_id(&db, rid).is_none_or(|r| r.created_at != created_at) {
            return fail(
                "account_removed",
                "This mailbox was removed while reconnecting. Existing accounts are unchanged.",
            );
        }
    }

    let existing_row = account_by_email(&db, &email);
    let id = existing_row
        .as_ref()
        .map_or_else(|| format!("imap-{}", random_hex(8)), |r| r.id.clone());

    let previous = match host.read_secret(&id) {
        Ok(p) => p,
        Err(_) => {
            return fail(
                "keychain",
                "Could not read saved credentials. This account was not changed.",
            )
        }
    };
    if host.write_secret(&id, &password).is_err() {
        return fail(
            "keychain",
            "Could not save credentials. Previous account settings and credentials were retained.",
        );
    }

    let input = UpsertAccountInput {
        id: &id,
        email: &email,
        username: &username,
        profile,
        imap_host: &imap_host,
        imap_port,
        imap_tls,
        smtp_host: &smtp_host,
        smtp_port,
        smtp_tls,
        delimiter: &delimiter,
        auth_kind: "password",
        mail_transport: "imap",
        display_name: None,
        created_at: effective_now_ms(&overrides),
    };
    if upsert_account_and_folders(
        &mut db,
        existing_row.is_some(),
        &input,
        Some(&folders),
        false,
    )
    .is_err()
    {
        let restored = match previous {
            Some(ref prev) => host.write_secret(&id, prev).is_ok(),
            None => host.delete_secret(&id).is_ok(),
        };
        return fail(
            "storage",
            if restored {
                "Could not save this account. Previous account settings and credentials were restored."
            } else {
                "Could not restore credentials after a storage failure. Reconnect the mailbox."
            },
        );
    }

    let views = account_views(&db);
    host.emit_event(
        "mail:accountsUpdated",
        json!({ "source": "server", "accounts": views }),
    );
    let view = account_by_id(&db, &id)
        .map(|row| account_view(&db, &row, 0))
        .unwrap_or(Value::Null);
    ok(view)
}

fn parse_provider(raw: &str) -> Option<Provider> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "google" | "gmail" => Some(Provider::Google),
        "microsoft" | "outlook" | "office365" => Some(Provider::Microsoft),
        _ => None,
    }
}

fn provider_str(provider: Provider) -> &'static str {
    match provider {
        Provider::Google => "google",
        Provider::Microsoft => "microsoft",
    }
}

fn purpose_str(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Imap => "imap",
        Purpose::Organize => "organize",
        Purpose::Calendar => "calendar",
        Purpose::Rules => "rules",
        Purpose::Vacation => "vacation",
        Purpose::Bundle => "bundle",
    }
}

struct SignedOAuthResult {
    email: String,
    display_name: Option<String>,
    grant: StoredOAuthGrant,
    requested_scopes: String,
}

fn http_exchange_production(
    req: &TokenExchangeRequest<'_>,
    shared_session: Option<&HttpSession>,
) -> Result<StoredOAuthGrant, Value> {
    let token_url = match req.provider {
        Provider::Google => "https://oauth2.googleapis.com/token",
        Provider::Microsoft => "https://login.microsoftonline.com/common/oauth2/v2.0/token",
    };
    let scopes = scopes_for(req.provider, req.purpose);
    if req.provider == Provider::Microsoft {
        assert_microsoft_resource_scopes(scopes)
            .map_err(|e| fail_redacted(&e, "Microsoft resource isolation violated."))?;
    }
    let mut form = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", req.code.to_owned()),
        ("redirect_uri", req.redirect_uri.to_owned()),
        ("client_id", req.client_id.to_owned()),
        ("code_verifier", req.verifier.to_owned()),
    ];
    if let Some(secret) = req.client_secret.filter(|s| !s.is_empty()) {
        form.push(("client_secret", secret.to_owned()));
    }
    if req.provider == Provider::Microsoft {
        form.push(("scope", scopes.to_owned()));
    }
    let owned_session;
    let session = match shared_session {
        Some(s) => s,
        None => {
            owned_session = HttpSession::new(Duration::from_secs(15), Policy::none(), true)?;
            &owned_session
        }
    };
    let (status, body) = session.block_on(async {
        let resp = session
            .client()
            .post(token_url)
            .form(&form)
            .send()
            .await
            .map_err(|_| fail("oauth", "OAuth token exchange failed."))?;
        let st = resp.status().as_u16();
        let txt = read_bounded_text(resp, MAX_HTTP_BODY_BYTES)
            .await
            .map_err(|_| fail("oauth", "OAuth token response exceeded size limit."))?;
        Ok::<(u16, String), Value>((st, txt))
    })?;
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        return Err(fail("oauth", "Provider rejected OAuth token exchange."));
    }
    let access_token = parsed["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail("oauth", "Provider did not return an access token."))?
        .to_owned();
    let refresh_token = parsed["refresh_token"].as_str().unwrap_or("").to_owned();
    let expires_in = parsed["expires_in"].as_i64().unwrap_or(3600).max(1);
    let granted_scopes = parsed["scope"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(scopes)
        .to_owned();
    Ok(StoredOAuthGrant {
        access_token,
        refresh_token,
        expires_at_ms: req.now_ms.saturating_add(expires_in.saturating_mul(1000)),
        granted_scopes,
        google_client_id: (req.provider == Provider::Google).then(|| req.client_id.to_owned()),
    })
}

fn fetch_profile_email(
    provider: Provider,
    purpose: Purpose,
    access_token: &str,
    overrides: &TestLoopbackEndpoints,
    shared_session: Option<&HttpSession>,
) -> Result<(String, Option<String>), Value> {
    let url = if provider == Provider::Google {
        if let Some(port) = overrides.api_port.or(overrides.gmail_port) {
            if matches!(
                purpose,
                Purpose::Bundle | Purpose::Calendar | Purpose::Rules | Purpose::Vacation
            ) {
                format!("http://127.0.0.1:{port}/v1/userinfo")
            } else {
                format!("http://127.0.0.1:{port}/gmail/v1/users/me/profile")
            }
        } else if matches!(
            purpose,
            Purpose::Bundle | Purpose::Calendar | Purpose::Rules | Purpose::Vacation
        ) {
            "https://openidconnect.googleapis.com/v1/userinfo".to_owned()
        } else {
            "https://gmail.googleapis.com/gmail/v1/users/me/profile".to_owned()
        }
    } else if let Some(port) = overrides.api_port.or(overrides.graph_port) {
        format!("http://127.0.0.1:{port}/v1.0/me?$select=mail,userPrincipalName")
    } else {
        "https://graph.microsoft.com/v1.0/me?$select=mail,userPrincipalName".to_owned()
    };

    let is_loopback = overrides
        .api_port
        .or(overrides.gmail_port)
        .or(overrides.graph_port)
        .is_some();
    let owned_session;
    let session = match shared_session {
        Some(s) => s,
        None => {
            owned_session =
                HttpSession::new(Duration::from_secs(15), Policy::none(), !is_loopback)?;
            &owned_session
        }
    };
    let (status, body) = session.block_on(async {
        let resp = session
            .client()
            .get(&url)
            .bearer_auth(access_token)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|_| fail("oauth", "Could not fetch signed-in mailbox profile."))?;
        let st = resp.status().as_u16();
        let txt = read_bounded_text(resp, MAX_HTTP_BODY_BYTES)
            .await
            .map_err(|_| fail("oauth", "Profile response exceeded size limit."))?;
        Ok::<(u16, String), Value>((st, txt))
    })?;
    if !(200..300).contains(&status) {
        return Err(fail("oauth", "Provider rejected mailbox profile request."));
    }
    let json: Value = serde_json::from_str(&body)
        .map_err(|_| fail("oauth", "Provider returned invalid profile JSON."))?;
    let email = json["emailAddress"]
        .as_str()
        .or_else(|| json["email"].as_str())
        .or_else(|| json["mail"].as_str())
        .or_else(|| json["userPrincipalName"].as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if email.is_empty() || !email.contains('@') {
        return Err(fail(
            "oauth",
            "Provider profile did not include an email address.",
        ));
    }
    let display_name = json["displayName"]
        .as_str()
        .or_else(|| json["name"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok((email, display_name))
}

fn perform_oauth_signin(
    host: &mut dyn SpokeHost,
    provider: Provider,
    purpose: Purpose,
    login_hint: Option<&str>,
    auth_code_override: Option<&str>,
) -> Result<SignedOAuthResult, Value> {
    let overrides = TestLoopbackEndpoints::from_env();
    let (client_id, client_secret) = match provider {
        Provider::Google => {
            let Some(cfg) = load_google_client(host.profile_dir()) else {
                return Err(fail(
                    "oauth_not_ready",
                    "Google Desktop OAuth is not configured. Import a Desktop client JSON in Settings → Accounts.",
                ));
            };
            (cfg.client_id, Some(cfg.client_secret))
        }
        Provider::Microsoft => (MICROSOFT_CLIENT_ID.to_owned(), None),
    };
    let (state, verifier) = generate_pkce_state_and_verifier()?;
    let server = LoopbackCallbackServer::bind(provider, purpose, state.clone())
        .map_err(|e| fail_redacted(&e, "Could not start local OAuth callback listener."))?;
    let redirect_uri = server.redirect_uri();
    let base_auth = match provider {
        Provider::Google => "https://accounts.google.com/o/oauth2/v2/auth",
        Provider::Microsoft => "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
    };
    let auth_url = build_authorize_url(&AuthorizeUrlRequest {
        base_authorize_url: base_auth,
        provider,
        purpose,
        client_id: &client_id,
        redirect_uri: &redirect_uri,
        state: &state,
        verifier: &verifier,
        login_hint,
    })
    .map_err(|e| fail_redacted(&e, "Could not build OAuth authorization URL."))?;

    host.diagnostics_note("oauth", "Awaiting loopback OAuth callback");

    if overrides.oauth_cancel_after_bind {
        let _ = bump_oauth_generation();
        return Err(fail("oauth_cancelled", "Sign-in canceled."));
    }

    // In loopback test mode, simulate the browser redirect back to our bound 127.0.0.1 callback port.
    let simulated_code = auth_code_override.or(overrides.auth_code.as_deref());
    if let Some(code) = simulated_code {
        let path = morrow_mail_client::oauth_flow::redirect_path(provider, purpose);
        let port = server.port;
        let code_owned = code.to_owned();
        let state_owned = state.clone();
        std::thread::spawn(move || {
            let _ = morrow_mail_client::oauth_flow::loopback_http_request(
                port,
                "GET",
                &format!("{path}?code={code_owned}&state={state_owned}"),
                &[],
                None,
            );
        });
    } else {
        host.open_external_url(&auth_url).map_err(|_| {
            fail(
                "oauth_unavailable",
                "Could not open the sign-in browser window.",
            )
        })?;
    }

    let timeout = if simulated_code.is_some() {
        Duration::from_secs(5)
    } else {
        Duration::from_secs(120)
    };
    let cb = server
        .wait_for_code(timeout)
        .map_err(|e| fail_redacted(&e, "OAuth sign-in did not complete."))?;

    let token_port = match provider {
        Provider::Google => overrides.token_port,
        Provider::Microsoft => overrides.microsoft_token_port.or(overrides.token_port),
    };
    let is_loopback_http = token_port.is_some()
        || overrides
            .api_port
            .or(overrides.gmail_port)
            .or(overrides.graph_port)
            .is_some();
    let http_session =
        HttpSession::new(Duration::from_secs(15), Policy::none(), !is_loopback_http)?;
    let now = effective_now_ms(&overrides);
    let grant = if let Some(port) = token_port {
        let mut g = exchange_loopback(&TokenExchangeRequest {
            port,
            provider,
            purpose,
            client_id: &client_id,
            client_secret: client_secret.as_deref(),
            code: &cb.code,
            redirect_uri: &redirect_uri,
            verifier: &verifier,
            now_ms: now,
        })
        .map_err(|e| fail_redacted(&e, "OAuth token exchange failed."))?;
        // In case test loopback server returned custom scopes for purpose != Imap:
        if g.granted_scopes.is_empty() {
            g.granted_scopes = scopes_for(provider, purpose).to_owned();
        }
        g
    } else {
        http_exchange_production(
            &TokenExchangeRequest {
                port: 0,
                provider,
                purpose,
                client_id: &client_id,
                client_secret: client_secret.as_deref(),
                code: &cb.code,
                redirect_uri: &redirect_uri,
                verifier: &verifier,
                now_ms: now,
            },
            Some(&http_session),
        )?
    };

    let (email, display_name) = fetch_profile_email(
        provider,
        purpose,
        &grant.access_token,
        &overrides,
        Some(&http_session),
    )?;
    if provider == Provider::Microsoft {
        let expected_target = if purpose == Purpose::Imap {
            ResourceTarget::MicrosoftOutlook
        } else {
            ResourceTarget::MicrosoftGraph
        };
        let slot_name = if purpose == Purpose::Imap {
            "acct-check"
        } else {
            "acct-check:bundle"
        };
        assert_microsoft_token_usage(slot_name, expected_target, &grant.access_token)
            .map_err(|e| fail_redacted(&e, "Microsoft token audience mismatch."))?;
    }

    Ok(SignedOAuthResult {
        email,
        display_name,
        grant,
        requested_scopes: scopes_for(provider, purpose).to_owned(),
    })
}

pub fn add_account(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let raw_prov = payload["provider"]
        .as_str()
        .or_else(|| payload["platform"].as_str())
        .or_else(|| payload["type"].as_str())
        .unwrap_or("google");
    let expected_id = payload["expectedAccountId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    connect_oauth_account(host, raw_prov, expected_id.as_deref(), false)
}

pub fn migrate_gmail(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let account_id = payload["accountId"].as_str().unwrap_or("");
    let Some(account) = account_by_id(&db, account_id) else {
        return fail("invalid", "Choose a connected Google OAuth mailbox.");
    };
    if account.profile != "gmail" || account.auth_kind != "oauth2" {
        return fail("invalid", "Choose a connected Google OAuth mailbox.");
    }
    if payload["confirmed"].as_bool() != Some(true) {
        return fail(
            "confirmation_required",
            "Review Gmail API migration and reauthorization before continuing.",
        );
    }
    if account.mail_transport != "gmail_api" && gmail_migration_blockers(&db, &account.id) > 0 {
        return fail(
            "conflict",
            "Finish or resolve pending mail actions before migrating Gmail.",
        );
    }
    drop(db);
    connect_oauth_account(host, "google", Some(&account.id), true)
}

fn connect_oauth_account(
    host: &mut dyn SpokeHost,
    raw_provider: &str,
    expected_account_id: Option<&str>,
    migrate_gmail_flag: bool,
) -> Value {
    let Some(provider) = parse_provider(raw_provider) else {
        return fail("oauth", "Unsupported OAuth provider.");
    };
    let _lease = if provider == Provider::Google {
        match GOOGLE_CLIENT_LEASE.acquire() {
            Ok(guard) => Some(guard),
            Err(e) => {
                return fail_redacted(
                    &e,
                    "Finish or cancel Google sign-in before starting another.",
                )
            }
        }
    } else {
        None
    };

    let gen = bump_oauth_generation();
    let mut db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let pinned_accounts: Vec<AccountRecord> = crate::storage::list_accounts(&db);
    let expected =
        expected_account_id.and_then(|eid| pinned_accounts.iter().find(|r| r.id == eid).cloned());
    if expected_account_id.is_some() && expected.is_none() {
        return fail(
            "account_mismatch",
            "Sign in with the mailbox named in Reconnect. Existing accounts and credentials are unchanged.",
        );
    }
    if let Some(ref exp) = expected {
        if exp.profile == "gmail"
            && exp.auth_kind == "oauth2"
            && exp.mail_transport != "gmail_api"
            && !migrate_gmail_flag
        {
            return fail(
                "gmail_migration_required",
                "Review Migrate Gmail to Gmail API in Settings → Accounts first. Google OAuth remains available; cached mail and drafts stay in this account.",
            );
        }
    }
    let expected_secret = expected
        .as_ref()
        .and_then(|exp| host.read_secret(&exp.id).ok().flatten());

    let primary_purpose = if provider == Provider::Google {
        Purpose::Bundle
    } else {
        Purpose::Imap
    };
    let signed = match perform_oauth_signin(
        host,
        provider,
        primary_purpose,
        expected.as_ref().map(|r| r.email.as_str()),
        None,
    ) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if current_oauth_generation() != gen {
        return fail("oauth_cancelled", "Sign-in canceled.");
    }
    if let Some(ref exp) = expected {
        if verify_profile_email(&exp.email, &signed.email).is_err() {
            return fail(
                "account_mismatch",
                "Sign in with the mailbox named in Reconnect. Existing accounts and credentials are unchanged.",
            );
        }
    }

    let reconnect = expected.clone().or_else(|| {
        pinned_accounts
            .iter()
            .find(|r| r.email.eq_ignore_ascii_case(&signed.email))
            .cloned()
    });
    if let Some(ref rec) = reconnect {
        let current = account_by_id(&db, &rec.id);
        if current
            .as_ref()
            .is_none_or(|c| c.created_at != rec.created_at)
        {
            return fail(
                "account_removed",
                "This mailbox was removed while signing in. Existing accounts are unchanged.",
            );
        }
    }
    if !has_purpose_scopes(&signed.grant.granted_scopes, provider_str(provider), "imap") {
        return fail(
            "scope_missing",
            "The provider did not grant mail access permissions.",
        );
    }

    let existing = account_by_email(&db, &signed.email);
    if let Some(ref ex) = existing {
        if ex.profile == "gmail"
            && ex.auth_kind == "oauth2"
            && ex.mail_transport != "gmail_api"
            && !migrate_gmail_flag
        {
            return fail(
                "gmail_migration_required",
                "Review Gmail API migration in Settings → Accounts. Existing mail and credentials were retained.",
            );
        }
    }

    let id = existing
        .as_ref()
        .map_or_else(|| format!("oauth-{}", random_hex(8)), |r| r.id.clone());

    if current_oauth_generation() != gen {
        return fail(
            "oauth_cancelled",
            "Sign-in canceled. The current connection was retained.",
        );
    }
    if provider == Provider::Google {
        let configured_cid = load_google_client(host.profile_dir()).map(|c| c.client_id);
        if let Err(err) = validate_google_client_id(
            signed.grant.google_client_id.as_deref(),
            configured_cid.as_deref(),
        ) {
            return fail_redacted(
                &err,
                "Google Desktop client changed or unavailable. Sign in again.",
            );
        }
        let needs_gmail_migration = existing
            .as_ref()
            .is_some_and(|ex| ex.mail_transport != "gmail_api");
        if needs_gmail_migration && gmail_migration_blockers(&db, &id) > 0 {
            return fail(
                "conflict",
                "Finish or resolve pending mail actions before migrating Gmail.",
            );
        }
    }
    if let Some(ref exp) = expected {
        if host.read_secret(&id).ok().flatten() != expected_secret {
            return fail(
                "conflict",
                "The mailbox credentials changed during sign-in. Retry for the current connection.",
            );
        }
        if account_by_id(&db, &exp.id).is_none_or(|c| c.created_at != exp.created_at) {
            return fail(
                "account_removed",
                "This mailbox was removed while signing in.",
            );
        }
    }

    let mut grant_to_save = signed.grant.clone();
    if grant_to_save.access_token.trim().is_empty() {
        return fail(
            "oauth",
            "Provider did not return an access token. Existing credentials are unchanged.",
        );
    }
    if grant_to_save.refresh_token.trim().is_empty() {
        let preserved = existing.as_ref().and_then(|_| {
            crate::oauth_google::read_grant_blob(host, &id).filter(|prev| {
                prev.provider == provider_str(provider)
                    && !prev.refresh_token.trim().is_empty()
                    && (provider != Provider::Google
                        || validate_google_client_id(
                            prev.google_client_id.as_deref(),
                            signed.grant.google_client_id.as_deref(),
                        )
                        .is_ok())
            })
        });
        if let Some(prev) = preserved {
            grant_to_save.refresh_token = prev.refresh_token;
        } else {
            return fail(
                "oauth",
                "Provider did not return offline access. Existing credentials are unchanged.",
            );
        }
    }

    let serialized_main = serde_json::to_string(&StoredGrantBlob::from_oauth_grant(
        provider_str(provider),
        "imap",
        &signed.requested_scopes,
        &grant_to_save,
    ))
    .unwrap_or_default();

    let mut writes: Vec<(String, Option<String>)> = vec![(id.clone(), Some(serialized_main))];
    if provider == Provider::Google {
        if let Some(ref ex) = existing {
            for purpose in ["calendar", "organize", "rules", "vacation"] {
                let key = format!("{id}:{purpose}");
                if has_purpose_scopes(&signed.grant.granted_scopes, "google", purpose) {
                    if host.read_secret(&key).ok().flatten().is_some() {
                        writes.push((key, None));
                    }
                    continue;
                }
                if let Some(legacy) = grant_for_preservation(host, ex, purpose) {
                    writes.push((key, Some(legacy)));
                }
            }
            if host
                .read_secret(&format!("{id}:bundle"))
                .ok()
                .flatten()
                .is_some()
            {
                writes.push((format!("{id}:bundle"), None));
            }
        }
    }

    let mut previous_secrets: Vec<(String, Option<String>)> = Vec::with_capacity(writes.len());
    for (k, _) in &writes {
        previous_secrets.push((k.clone(), host.read_secret(k).ok().flatten()));
    }
    let mut written_keys = Vec::new();
    let mut write_failed = false;
    for (k, v) in &writes {
        written_keys.push(k.clone());
        let res = match v {
            Some(val) => host.write_secret(k, val),
            None => host.delete_secret(k).map(|_| ()),
        };
        if res.is_err() {
            write_failed = true;
            break;
        }
    }
    if write_failed {
        let restored = restore_secrets(host, &previous_secrets, &written_keys);
        return fail(
            "keychain",
            if restored {
                "Could not save credentials. Previous credentials were restored."
            } else {
                "Could not restore all credentials after a storage failure. Reconnect the mailbox."
            },
        );
    }

    let overrides = TestLoopbackEndpoints::from_env();
    let ep = if provider == Provider::Google {
        preset_endpoints("gmail").unwrap()
    } else {
        preset_endpoints("outlook").unwrap()
    };
    let profile_name = if provider == Provider::Google {
        "gmail"
    } else {
        "outlook"
    };
    let now_connect = effective_now_ms(&overrides);
    let mut effective_delimiter = "/".to_owned();
    let mut listed_imap_folders: Option<Vec<FolderSpec>> = None;
    if provider == Provider::Microsoft {
        let test_mode_without_imap = overrides.imap_port.is_none()
            && (overrides.token_port.is_some()
                || overrides.microsoft_token_port.is_some()
                || overrides.api_port.is_some()
                || overrides.graph_port.is_some());
        if !test_mode_without_imap {
            let eff_imap_port = overrides.imap_port.unwrap_or(ep.imap_port);
            let is_loopback_imap = overrides.imap_port.is_some();
            if let Ok(rt) = tokio_rt() {
                if let Ok((delim, listed)) = rt.block_on(imap_xoauth2_list(
                    ep.imap_host,
                    eff_imap_port,
                    ep.imap_port,
                    ep.imap_tls,
                    is_loopback_imap,
                    &signed.email,
                    &grant_to_save.access_token,
                )) {
                    if !listed.is_empty() {
                        effective_delimiter = delim;
                        listed_imap_folders = Some(listed);
                        mark_imap_folder_list_refreshed(&id, now_connect);
                    }
                }
            }
        }
    }
    let input = UpsertAccountInput {
        id: &id,
        email: &signed.email,
        username: &signed.email,
        profile: profile_name,
        imap_host: ep.imap_host,
        imap_port: ep.imap_port,
        imap_tls: ep.imap_tls,
        smtp_host: ep.smtp_host,
        smtp_port: ep.smtp_port,
        smtp_tls: ep.smtp_tls,
        delimiter: &effective_delimiter,
        auth_kind: "oauth2",
        mail_transport: if provider == Provider::Google {
            "gmail_api"
        } else {
            "imap"
        },
        display_name: signed.display_name.as_deref(),
        created_at: now_connect,
    };
    let default_folders = if existing.is_none() && listed_imap_folders.is_none() {
        Some(vec![
            (
                "INBOX".into(),
                "Inbox".into(),
                Some("inbox".into()),
                Some("INBOX".into()),
            ),
            (
                "Sent".into(),
                "Sent".into(),
                Some("sentitems".into()),
                Some("SENT".into()),
            ),
            (
                "Drafts".into(),
                "Drafts".into(),
                Some("drafts".into()),
                Some("DRAFT".into()),
            ),
            (
                "Trash".into(),
                "Trash".into(),
                Some("deleteditems".into()),
                Some("TRASH".into()),
            ),
        ])
    } else {
        None
    };
    let folders_for_upsert = if existing.is_none() {
        listed_imap_folders
            .as_deref()
            .or(default_folders.as_deref())
    } else {
        None
    };

    let enable_gmail_api = provider == Provider::Google
        && existing
            .as_ref()
            .is_none_or(|ex| ex.mail_transport != "gmail_api");
    let detached_drafts = match upsert_account_and_folders(
        &mut db,
        existing.is_some(),
        &input,
        folders_for_upsert,
        enable_gmail_api,
    ) {
        Ok(d) => d,
        Err(_) => {
            let restored = restore_secrets(host, &previous_secrets, &written_keys);
            return fail(
                "storage",
                if restored {
                    "Could not save this account. Previous credentials were restored."
                } else {
                    "Could not restore all credentials after a storage failure. Reconnect the mailbox."
                },
            );
        }
    };
    if existing.is_some() {
        if let Some(ref listed) = listed_imap_folders {
            let _ = reconcile_imap_folder_list(&mut db, &id, &effective_delimiter, listed);
        }
    }
    mark_oauth_committed(&id);

    let mut grant_warning = String::new();
    if provider == Provider::Microsoft {
        // Microsoft keeps Outlook IMAP/SMTP and Graph feature bundle in two separate consent dialogs.
        let bundle_res = grant_purpose_inner(
            host,
            &db,
            &id,
            Purpose::Bundle,
            false,
            overrides.second_auth_code.as_deref(),
        );
        if bundle_res["value"]["success"].as_bool() != Some(true) {
            grant_warning = bundle_res["value"]["error"]["message"]
                .as_str()
                .unwrap_or("Could not finish feature sign-in. Mail remains connected; enable the missing features to try again.")
                .to_owned();
        }
    }

    let Some(current) = account_by_id(&db, &id) else {
        return fail("oauth_cancelled", "Sign-in stopped.");
    };
    if current_oauth_generation() != gen {
        return fail(
            "oauth_cancelled",
            "Sign-in stopped. Any saved mailbox connection was retained.",
        );
    }

    let check_purposes: &[&str] = if provider == Provider::Google {
        &["organize", "vacation", "rules"]
    } else {
        &["calendar", "organize", "vacation", "rules"]
    };
    let missing: Vec<&str> = check_purposes
        .iter()
        .copied()
        .filter(|p| !gate_account(host, &current, p).ok)
        .collect();
    if !missing.is_empty() && grant_warning.is_empty() {
        grant_warning =
            "Some feature permissions were not granted. Enable the missing features to try again."
                .to_owned();
    }
    if detached_drafts > 0 {
        if !grant_warning.is_empty() {
            grant_warning.push(' ');
        }
        grant_warning.push_str(&format!(
            "{detached_drafts} unuploaded draft edit(s) were kept locally. Save them again; an earlier server copy may remain."
        ));
    }

    let views = account_views(&db);
    host.emit_event(
        "mail:accountsUpdated",
        json!({ "source": "server", "accounts": views, "activeAccountId": id, "folderId": "" }),
    );
    let mut view = account_view(&db, &current, 0);
    if let Some(obj) = view.as_object_mut() {
        obj.insert("grantWarning".into(), json!(grant_warning));
        obj.insert("missingPermissions".into(), json!(missing));
    }
    ok(view)
}

fn restore_secrets(
    host: &mut dyn SpokeHost,
    previous: &[(String, Option<String>)],
    written: &[String],
) -> bool {
    let mut ok_all = true;
    for key in written.iter().rev() {
        let prev = previous
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| v.as_ref());
        let res = match prev {
            Some(val) => host.write_secret(key, val),
            None => host.delete_secret(key).map(|_| ()),
        };
        if res.is_err() {
            ok_all = false;
        }
    }
    ok_all
}

pub fn cancel_oauth(host: &mut dyn SpokeHost) -> Value {
    let _ = bump_oauth_generation();
    if let Ok(db) = open_mail_db(host.profile_dir()) {
        let mut changed = false;
        for row in crate::storage::list_accounts(&db) {
            if row.auth_kind == "oauth2" && !was_oauth_committed(&row.id) {
                let missing = host.read_secret(&row.id).ok().flatten().is_none();
                if missing && row.auth_error.as_deref().is_none_or(str::is_empty) {
                    set_auth_error(
                        &db,
                        &row.id,
                        Some("Mailbox credentials are unavailable. Sign in again to reconnect. Local mail is retained."),
                    );
                    changed = true;
                }
            }
        }
        if changed {
            let views = account_views(&db);
            host.emit_event(
                "mail:accountsUpdated",
                json!({ "source": "server", "accounts": views }),
            );
        }
    }
    ok(json!({ "canceled": true }))
}

pub fn grant_purpose(host: &mut dyn SpokeHost, payload: &Value, purpose: Purpose) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let account_id = payload["accountId"]
        .as_str()
        .or_else(|| payload["id"].as_str())
        .unwrap_or("");
    let force_reauthorize = payload["forceReauthorize"].as_bool() == Some(true);
    let _lease = if account_by_id(&db, account_id).is_some_and(|a| a.provider() == "google") {
        match GOOGLE_CLIENT_LEASE.acquire() {
            Ok(g) => Some(g),
            Err(e) => return fail_redacted(&e, "Finish or cancel Google sign-in before retrying."),
        }
    } else {
        None
    };
    grant_purpose_inner(host, &db, account_id, purpose, force_reauthorize, None)
}

fn grant_result(host: &dyn SpokeHost, account: &AccountRecord, purpose: Purpose) -> Value {
    let p_str = purpose_str(purpose);
    let provider = account.provider();
    let missing: Vec<&str> = ["organize", "calendar", "rules", "vacation"]
        .into_iter()
        .filter(|name| !gate_account(host, account, name).ok)
        .collect();
    let api = if purpose == Purpose::Bundle {
        missing
            .iter()
            .filter(|&&name| provider != "google" || name != "calendar")
            .count()
            == 0
    } else {
        gate_account(host, account, p_str).ok
    };
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let (_k, blob) = select_secret_key(host, account, p_str, cid);
    ok(json!({
        "accountId": account.id,
        "email": account.email,
        "provider": provider,
        "purpose": p_str,
        "api": api,
        "missing": missing,
        "reason": "",
        "grantedScopes": blob.map(|b| b.granted_scopes).unwrap_or_default(),
    }))
}

fn grant_purpose_inner(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account_id: &str,
    purpose: Purpose,
    force_reauthorize: bool,
    auth_code_override: Option<&str>,
) -> Value {
    let Some(account) = account_by_id(db, account_id) else {
        return fail("no_account", "Connect the mailbox first.");
    };
    let provider_name = account.provider();
    let Some(provider) = parse_provider(provider_name) else {
        return fail(
            "imap_only",
            "These permissions need a Google or Microsoft account.",
        );
    };
    if provider == Provider::Google && load_google_client(host.profile_dir()).is_none() {
        return fail(
            "oauth_not_ready",
            "Google Desktop OAuth is not configured. Import a Desktop client JSON in Settings → Accounts.",
        );
    }
    let already = grant_result(host, &account, purpose);
    if already["value"]["data"]["api"].as_bool() == Some(true) && !force_reauthorize {
        return already;
    }

    let p_str = purpose_str(purpose);
    let identity_secret = host.read_secret(&account.id).ok().flatten();
    let bundle_secret = host
        .read_secret(&format!("{}:bundle", account.id))
        .ok()
        .flatten();
    let feature_secret = host
        .read_secret(&format!("{}:{p_str}", account.id))
        .ok()
        .flatten();

    let sign_purpose = if provider == Provider::Google && purpose == Purpose::Calendar {
        Purpose::Calendar
    } else {
        Purpose::Bundle
    };
    let signed = match perform_oauth_signin(
        host,
        provider,
        sign_purpose,
        Some(&account.email),
        auth_code_override,
    ) {
        Ok(s) => s,
        Err(e) => return e,
    };

    let current = account_by_id(db, &account.id);
    if current
        .as_ref()
        .is_none_or(|c| !c.email.eq_ignore_ascii_case(&account.email))
        || host.read_secret(&account.id).ok().flatten() != identity_secret
        || host
            .read_secret(&format!("{}:bundle", account.id))
            .ok()
            .flatten()
            != bundle_secret
        || host
            .read_secret(&format!("{}:{p_str}", account.id))
            .ok()
            .flatten()
            != feature_secret
    {
        return fail(
            "conflict",
            "This mailbox connection changed. Try again for the selected account.",
        );
    }

    if verify_profile_email(&account.email, &signed.email).is_err() {
        return fail(
            "account_mismatch",
            "Sign in with the selected mailbox. Existing credentials are unchanged.",
        );
    }
    if signed.grant.refresh_token.is_empty() || signed.grant.access_token.is_empty() {
        return fail(
            "oauth",
            "Provider did not return offline access. Existing credentials are unchanged.",
        );
    }
    if provider == Provider::Google {
        let configured_cid = load_google_client(host.profile_dir()).map(|c| c.client_id);
        if let Err(err) = validate_google_client_id(
            signed.grant.google_client_id.as_deref(),
            configured_cid.as_deref(),
        ) {
            return fail_redacted(
                &err,
                "Google Desktop client changed or unavailable. Sign in again.",
            );
        }
    }

    let separate_calendar = provider == Provider::Google && purpose == Purpose::Calendar;
    let granted_scopes = &signed.grant.granted_scopes;
    if separate_calendar && !has_purpose_scopes(granted_scopes, provider_name, "calendar") {
        return fail(
            "scope_missing",
            "Google did not grant complete Calendar permissions. Existing credentials are unchanged.",
        );
    }
    let api_purposes = ["organize", "calendar", "rules", "vacation"];
    if !api_purposes
        .iter()
        .any(|p| has_purpose_scopes(granted_scopes, provider_name, p))
    {
        return fail(
            "scope_missing",
            if purpose == Purpose::Bundle {
                "The provider did not grant the requested feature permissions. Existing credentials are unchanged."
            } else {
                missing_grant_message(provider_name, p_str)
            },
        );
    }

    let key = format!(
        "{}:{}",
        account.id,
        if separate_calendar {
            "calendar"
        } else {
            "bundle"
        }
    );
    let prev_bundle_blob = crate::oauth_google::read_grant_blob(host, &key);
    let mut writes: Vec<(String, Option<String>)> = Vec::new();
    if !separate_calendar {
        if let Some(ref prev_b) = prev_bundle_blob {
            for p in api_purposes {
                if has_purpose_scopes(&prev_b.granted_scopes, provider_name, p)
                    && !has_purpose_scopes(granted_scopes, provider_name, p)
                {
                    if let Some(preserved) = grant_for_preservation(host, &account, p) {
                        let pkey = format!("{}:{p}", account.id);
                        if host.read_secret(&pkey).ok().flatten().as_deref() != Some(&preserved) {
                            writes.push((pkey, Some(preserved)));
                        }
                    }
                }
            }
        }
    }
    let blob_str = serde_json::to_string(&StoredGrantBlob::from_oauth_grant(
        provider_name,
        if separate_calendar {
            "calendar"
        } else {
            "bundle"
        },
        &signed.requested_scopes,
        &signed.grant,
    ))
    .unwrap_or_default();
    writes.push((key, Some(blob_str)));

    let mut previous_vals = Vec::with_capacity(writes.len());
    for (k, _) in &writes {
        previous_vals.push((k.clone(), host.read_secret(k).ok().flatten()));
    }
    let mut written_keys = Vec::new();
    let mut write_failed = false;
    for (k, v) in &writes {
        written_keys.push(k.clone());
        if let Some(val) = v {
            if host.write_secret(k, val).is_err() {
                write_failed = true;
                break;
            }
        }
    }
    if write_failed {
        let restored = restore_secrets(host, &previous_vals, &written_keys);
        return fail(
            "keychain",
            if restored {
                "Could not save permissions. Previous credentials were restored."
            } else {
                "Could not restore all credentials after a storage failure. Reconnect the affected features."
            },
        );
    }

    let res = grant_result(host, &account, purpose);
    if res["value"]["data"]["api"].as_bool() != Some(true) {
        return fail(
            "scope_missing",
            if purpose == Purpose::Bundle {
                "Some feature permissions were not granted. Mail and existing permissions were retained; enable the missing features to try again."
            } else {
                missing_grant_message(provider_name, p_str)
            },
        );
    }
    res
}

const REAUTH_PROMPT: &str = "Sign in again to reconnect this mailbox.";
const IMAP_FOLDER_LIST_TTL_MS: i64 = 5 * 60 * 1000;

static IMAP_FOLDER_LIST_REFRESHED_AT: LazyLock<Mutex<HashMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn mark_imap_folder_list_refreshed(account_id: &str, now_ms: i64) {
    let mut map = IMAP_FOLDER_LIST_REFRESHED_AT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.insert(account_id.to_owned(), now_ms);
}

fn imap_folder_list_stale(account_id: &str, now_ms: i64) -> bool {
    let map = IMAP_FOLDER_LIST_REFRESHED_AT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match map.get(account_id) {
        Some(&last) => now_ms.saturating_sub(last) >= IMAP_FOLDER_LIST_TTL_MS,
        None => true,
    }
}

#[derive(Debug, Clone)]
struct SyncError {
    code: &'static str,
    message: String,
}

impl SyncError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn sync(message: impl Into<String>) -> Self {
        Self::new("sync", message)
    }

    fn from_error_value(err: &Value) -> Self {
        let raw_code = err["value"]["error"]["code"].as_str().unwrap_or("sync");
        let code = match raw_code {
            "needs_auth" => "needs_auth",
            "provider_unavailable" => "provider_unavailable",
            "scope_missing" => "scope_missing",
            "oauth_not_ready" => "oauth_not_ready",
            "google_client_changed" => "google_client_changed",
            "account_removed" => "account_removed",
            "conflict" => "conflict",
            "auth" => "auth",
            _ => "sync",
        };
        let msg = err["value"]["error"]["message"]
            .as_str()
            .unwrap_or("Mail sync failed.")
            .to_owned();
        Self { code, message: msg }
    }
}

fn ensure_fresh_oauth_token(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    key: &str,
    blob: &StoredGrantBlob,
    overrides: &TestLoopbackEndpoints,
) -> Result<StoredGrantBlob, Value> {
    ensure_fresh_oauth_token_with_session(host, db, account, key, blob, overrides, None)
}

fn ensure_fresh_oauth_token_with_session(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    key: &str,
    blob: &StoredGrantBlob,
    overrides: &TestLoopbackEndpoints,
    shared_session: Option<&HttpSession>,
) -> Result<StoredGrantBlob, Value> {
    refresh_oauth_token_locked(
        host,
        db,
        account,
        key,
        blob,
        None,
        overrides,
        shared_session,
    )
}

#[allow(clippy::too_many_arguments)]
fn force_refresh_oauth_token_with_session(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    key: &str,
    blob: &StoredGrantBlob,
    failed_access_token: &str,
    overrides: &TestLoopbackEndpoints,
    shared_session: Option<&HttpSession>,
) -> Result<StoredGrantBlob, Value> {
    refresh_oauth_token_locked(
        host,
        db,
        account,
        key,
        blob,
        Some(failed_access_token),
        overrides,
        shared_session,
    )
}

fn is_primary_mail_secret_key(account: &AccountRecord, key: &str) -> bool {
    key == account.id
        || key == format!("{}:imap", account.id)
        || (account.mail_transport == "gmail_api" && key == format!("{}:bundle", account.id))
}

fn map_oauth_refresh_error(
    db: &rusqlite::Connection,
    account: &AccountRecord,
    key: &str,
    err: &morrow_mail_client::redacted_diag::RedactedError,
) -> Value {
    match err.code {
        SafeErrorCode::RateLimit | SafeErrorCode::OauthRefreshUnavailable => fail_with(
            "provider_unavailable",
            "OAuth provider is temporarily unavailable. Try again shortly.",
            err.status,
            true,
        ),
        SafeErrorCode::NeedsAuth => {
            if is_primary_mail_secret_key(account, key) {
                set_auth_error(db, &account.id, Some(REAUTH_PROMPT));
            }
            fail_with("needs_auth", REAUTH_PROMPT, err.status, false)
        }
        _ => fail_redacted(err, "Could not refresh OAuth access token."),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn refresh_oauth_token_for_transfer(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    key: &str,
    blob: &StoredGrantBlob,
    failed_access_token: Option<&str>,
    overrides: &TestLoopbackEndpoints,
) -> Result<StoredGrantBlob, Value> {
    refresh_oauth_token_locked_inner(
        host,
        None,
        account,
        key,
        blob,
        failed_access_token,
        overrides,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn refresh_oauth_token_locked(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    key: &str,
    blob: &StoredGrantBlob,
    failed_access_token: Option<&str>,
    overrides: &TestLoopbackEndpoints,
    shared_session: Option<&HttpSession>,
) -> Result<StoredGrantBlob, Value> {
    refresh_oauth_token_locked_inner(
        host,
        Some(db),
        account,
        key,
        blob,
        failed_access_token,
        overrides,
        shared_session,
    )
}

#[allow(clippy::too_many_arguments)]
fn refresh_oauth_token_locked_inner(
    host: &mut dyn SpokeHost,
    db: Option<&rusqlite::Connection>,
    account: &AccountRecord,
    key: &str,
    blob: &StoredGrantBlob,
    failed_access_token: Option<&str>,
    overrides: &TestLoopbackEndpoints,
    shared_session: Option<&HttpSession>,
) -> Result<StoredGrantBlob, Value> {
    let mark_auth_error = |conn_opt: Option<&rusqlite::Connection>| {
        if let Some(conn) = conn_opt {
            if is_primary_mail_secret_key(account, key) {
                set_auth_error(conn, &account.id, Some(REAUTH_PROMPT));
            }
        } else if is_primary_mail_secret_key(account, key) {
            if let Ok(conn) = open_mail_db(host.profile_dir()) {
                set_auth_error(&conn, &account.id, Some(REAUTH_PROMPT));
            }
        }
    };
    let map_refresh_err = |err: &morrow_mail_client::redacted_diag::RedactedError| {
        if let Some(conn) = db {
            map_oauth_refresh_error(conn, account, key, err)
        } else if let Ok(conn) = open_mail_db(host.profile_dir()) {
            map_oauth_refresh_error(&conn, account, key, err)
        } else {
            match err.code {
                SafeErrorCode::RateLimit | SafeErrorCode::OauthRefreshUnavailable => fail_with(
                    "provider_unavailable",
                    "OAuth provider is temporarily unavailable. Try again shortly.",
                    err.status,
                    true,
                ),
                SafeErrorCode::NeedsAuth => {
                    fail_with("needs_auth", REAUTH_PROMPT, err.status, false)
                }
                _ => fail_redacted(err, "Could not refresh OAuth access token."),
            }
        }
    };
    let provider = match account.provider() {
        "google" => Provider::Google,
        "microsoft" => Provider::Microsoft,
        _ => return Err(fail("oauth", "Unsupported OAuth provider.")),
    };
    let configured_google = if provider == Provider::Google {
        let Some(cfg) = load_google_client(host.profile_dir()) else {
            return Err(fail_with(
                "oauth_not_ready",
                "Google Desktop OAuth configuration is unavailable.",
                0,
                true,
            ));
        };
        if let Err(err) =
            validate_google_client_id(blob.google_client_id.as_deref(), Some(&cfg.client_id))
        {
            return Err(fail_redacted(
                &err,
                "Google Desktop client changed. Sign in again.",
            ));
        }
        Some(cfg)
    } else {
        None
    };

    let now = effective_now_ms(overrides);
    if failed_access_token.is_none() && !blob.needs_refresh(now) && !blob.access_token.is_empty() {
        return Ok(blob.clone());
    }

    // Single-flight per-(account_id, secret_key) lock: re-read Keychain after locking so
    // concurrent workers never double-rotate a Microsoft/Google refresh token.
    let slot_lock = acquire_oauth_refresh_lock(&account.id, key);
    let _refresh_guard = slot_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let latest_blob =
        crate::oauth_google::read_grant_blob(host, key).unwrap_or_else(|| blob.clone());
    let now = effective_now_ms(overrides);
    if let Some(failed_tok) = failed_access_token {
        if !latest_blob.access_token.is_empty() && latest_blob.access_token != failed_tok {
            return Ok(latest_blob);
        }
    } else if !latest_blob.needs_refresh(now) && !latest_blob.access_token.is_empty() {
        return Ok(latest_blob);
    }

    if latest_blob.refresh_token.trim().is_empty() {
        mark_auth_error(db);
        return Err(fail("needs_auth", REAUTH_PROMPT));
    }

    let (client_id, client_secret) = match &configured_google {
        Some(cfg) => (cfg.client_id.clone(), Some(cfg.client_secret.clone())),
        None => (MICROSOFT_CLIENT_ID.to_owned(), None),
    };
    let oauth_grant = latest_blob.to_oauth_grant();
    let token_port = match provider {
        Provider::Google => overrides.token_port,
        Provider::Microsoft => overrides.microsoft_token_port.or(overrides.token_port),
    };
    let renewed = if let Some(port) = token_port {
        refresh_loopback(
            port,
            provider,
            &oauth_grant,
            &client_id,
            client_secret.as_deref(),
            now,
        )
        .map_err(|e| map_refresh_err(&e))?
    } else {
        let token_url = match provider {
            Provider::Google => "https://oauth2.googleapis.com/token",
            Provider::Microsoft => "https://login.microsoftonline.com/common/oauth2/v2.0/token",
        };
        let mut form = vec![
            ("grant_type", "refresh_token".to_owned()),
            ("refresh_token", oauth_grant.refresh_token.clone()),
            ("client_id", client_id.clone()),
        ];
        if let Some(ref s) = client_secret {
            form.push(("client_secret", s.clone()));
        }
        if provider == Provider::Microsoft && !oauth_grant.granted_scopes.is_empty() {
            form.push(("scope", oauth_grant.granted_scopes.clone()));
        }
        let owned_session;
        let session = match shared_session {
            Some(s) => s,
            None => {
                owned_session = HttpSession::new(Duration::from_secs(15), Policy::none(), true)?;
                &owned_session
            }
        };
        let (st, txt) = session.block_on(async {
            let resp = session
                .client()
                .post(token_url)
                .form(&form)
                .send()
                .await
                .map_err(|_| {
                    fail_with(
                        "provider_unavailable",
                        "OAuth provider is temporarily unavailable. Try again shortly.",
                        0,
                        true,
                    )
                })?;
            let st = resp.status().as_u16();
            let txt = read_bounded_text(resp, MAX_HTTP_BODY_BYTES)
                .await
                .map_err(|_| fail("oauth", "OAuth token refresh response exceeded size limit."))?;
            Ok::<(u16, String), Value>((st, txt))
        })?;
        let parsed: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
        if !(200..300).contains(&st) {
            let mut classified = classify_token_error(st, &parsed);
            if st == 401
                && !matches!(
                    classified.code,
                    SafeErrorCode::RateLimit | SafeErrorCode::OauthRefreshUnavailable
                )
            {
                classified = morrow_mail_client::redacted_diag::RedactedError::new(
                    SafeErrorCode::NeedsAuth,
                    morrow_mail_client::redacted_diag::SafeOp::OAuthRefresh,
                )
                .with_status(401)
                .retryable(false);
            }
            return Err(map_refresh_err(&classified));
        }
        let new_access = parsed["access_token"].as_str().unwrap_or("").to_owned();
        let new_refresh = parsed["refresh_token"].as_str().map(ToOwned::to_owned);
        let exp = parsed["expires_in"].as_i64().unwrap_or(3600);
        let sc = parsed["scope"].as_str().map(ToOwned::to_owned);
        oauth_grant
            .apply_refresh(new_access, new_refresh, exp, sc, now)
            .map_err(|e| fail_redacted(&e, "OAuth token refresh failed."))?
    };

    // Recheck account incarnation after network wait before persisting!
    let owned_db = if db.is_none() {
        Some(
            open_mail_db(host.profile_dir())
                .map_err(|_| fail("mail_not_ready", "Local mail is still opening."))?,
        )
    } else {
        None
    };
    let check_db = db.or(owned_db.as_ref()).expect("db handle available");
    let Some(current) = account_by_id(check_db, &account.id) else {
        return Err(fail("account_removed", "This mailbox was removed."));
    };
    if current.created_at != account.created_at
        || current.auth_kind != account.auth_kind
        || current.mail_transport != account.mail_transport
    {
        return Err(fail(
            "conflict",
            "Mailbox connection changed during token refresh.",
        ));
    }

    let updated = StoredGrantBlob::from_oauth_grant(
        account.provider(),
        &latest_blob.purpose,
        &latest_blob.requested_scopes,
        &renewed,
    );
    let mut out_val = serde_json::to_value(&updated).unwrap_or(Value::Null);
    if let Ok(Some(prev_raw)) = host.read_secret(key) {
        if let Ok(prev_val) = serde_json::from_str::<Value>(&prev_raw) {
            if let Some(api_base) = prev_val.get("apiBaseUrl").and_then(Value::as_str) {
                if let Some(obj) = out_val.as_object_mut() {
                    obj.insert("apiBaseUrl".to_owned(), json!(api_base));
                }
            }
        }
    }
    let json_str = out_val.to_string();
    host.write_secret(key, &json_str)
        .map_err(|_| fail("keychain", "Could not persist refreshed OAuth grant."))?;
    if is_primary_mail_secret_key(account, key) && current.auth_error.is_some() {
        set_auth_error(check_db, &account.id, None);
    }
    Ok(updated)
}

impl StoredGrantBlob {
    fn needs_refresh(&self, now: i64) -> bool {
        self.to_oauth_grant().needs_refresh(now)
    }
}

pub type ImapRulePlanner = fn(&Value, &Value) -> Value;

pub fn list_from_network(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    list_from_network_with_imap_rule_planner(host, payload, None)
}

fn sanitize_sync_error(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(400));
    let mut prev_ws = false;
    let chars = raw.trim().chars();
    for ch in chars {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_ws && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_ws = true;
            }
            continue;
        }
        prev_ws = false;
        cleaned.push(ch);
    }
    let tokens: Vec<String> = cleaned
        .split_whitespace()
        .map(|tok| {
            let lower = tok.to_ascii_lowercase();
            if lower.starts_with("ya29.")
                || lower.starts_with("sk-")
                || lower.starts_with("eyj")
                || lower.contains("access_token=")
                || lower.contains("refresh_token=")
                || lower.contains("client_secret=")
                || lower.contains("password=")
                || (tok.len() > 48 && !tok.contains('/'))
            {
                "[redacted]".to_owned()
            } else {
                tok.to_owned()
            }
        })
        .collect();
    let joined = tokens.join(" ");
    let mut out = String::new();
    for ch in joined.chars().take(400) {
        out.push(ch);
    }
    let trimmed = out.trim().to_owned();
    if trimmed.is_empty() {
        "Mail sync failed.".to_owned()
    } else {
        trimmed
    }
}

pub fn list_from_network_with_imap_rule_planner(
    host: &mut dyn SpokeHost,
    payload: &Value,
    rule_planner: Option<ImapRulePlanner>,
) -> Value {
    let mut db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let account_id = payload["accountId"].as_str().unwrap_or("");
    let folder_id = payload["folderId"].as_str().unwrap_or("INBOX");
    let limit = payload["limit"].as_i64().unwrap_or(200).clamp(1, 2000);
    let offset = payload["offset"].as_i64().unwrap_or(0).max(0);

    let Some(account) = account_by_id(&db, account_id) else {
        return fail("not-found", "Choose a connected account before syncing.");
    };
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let has_config_and_creds = if account.mail_transport == "gmail_api" {
        select_secret_key(host, &account, "imap", cid).1.is_some()
    } else {
        let overrides = TestLoopbackEndpoints::from_env();
        let has_host = !account.imap_host.trim().is_empty() || overrides.imap_port.is_some();
        let has_creds = if account.auth_kind == "oauth2" {
            select_secret_key(host, &account, "imap", cid).1.is_some()
        } else {
            host.read_secret(&account.id)
                .ok()
                .flatten()
                .is_some_and(|s| !s.is_empty())
        };
        has_host && has_creds
    };
    if !has_config_and_creds {
        return fail(
            "auth",
            "Mailbox credentials or server settings are unavailable.",
        );
    }

    let mut sync_meta: Option<Value> = None;
    let mut initial_sync_done_override: Option<bool> = None;
    let mut new_inbox_arrivals: Vec<InboxArrival> = Vec::new();
    if is_online() {
        let sync_res = if account.mail_transport == "gmail_api" {
            sync_gmail_folder(host, &mut db, &account, folder_id, payload)
        } else {
            sync_imap_folder(host, &mut db, &account, folder_id, payload, rule_planner)
        };
        match sync_res {
            Err(sync_err) => {
                let safe_err = sanitize_sync_error(&sync_err.message);
                let mut cached = list_from_cache(&db, account_id, folder_id, limit, offset);
                if cached["total"].as_i64().unwrap_or(0) == 0 {
                    return fail(sync_err.code, &safe_err);
                }
                let now = now_ms();
                cached["sync"] = json!({
                    "accountId": account_id,
                    "folderId": folder_id,
                    "state": "error",
                    "code": sync_err.code,
                    "lastError": safe_err,
                    "message": safe_err,
                    "updatedAt": now,
                });
                return ok(cached);
            }
            Ok(outcome) => {
                initial_sync_done_override = Some(outcome.initial_sync_done);
                new_inbox_arrivals = outcome.new_inbox_arrivals;
                let now = now_ms();
                sync_meta = Some(json!({
                    "accountId": account_id,
                    "folderId": folder_id,
                    "state": "done",
                    "lastSuccessAt": now,
                    "updatedAt": now,
                }));
            }
        }
    }

    let mut result = list_from_cache(&db, account_id, folder_id, limit, offset);
    if let Some(done) = initial_sync_done_override {
        result["initialSyncDone"] = json!(done);
    }
    if let Some(sync) = sync_meta {
        result["sync"] = sync;
    }
    if !new_inbox_arrivals.is_empty() {
        result["newInboxArrivals"] = json!(new_inbox_arrivals);
    }
    ok(result)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InboxArrival {
    pub account_id: String,
    pub folder_id: String,
    pub message_id: String,
    pub dedup_key: String,
    pub provider_received_ms: i64,
    pub from_display: String,
    pub subject: String,
    pub snippet: String,
}

struct FolderSyncOutcome {
    initial_sync_done: bool,
    new_inbox_arrivals: Vec<InboxArrival>,
}

pub const MAX_ATTACHMENT_BYTES_CACHE: usize = 25 * 1024 * 1024;
const MAX_ATTACHMENT_RAW_RESPONSE_BYTES: usize = 35 * 1024 * 1024;
const MAX_UNSUB_RAW_MIME_BYTES: usize = 64 * 1024 * 1024;
const MAX_UNSUB_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
struct DecodedAttachmentBytes {
    attachment_id: String,
    filename: String,
    mime: String,
    data: Vec<u8>,
}

struct OwnedSyncedRow {
    id: String,
    gid: String,
    uid: i64,
    uid_validity: i64,
    thread_id: String,
    rfc_id: Option<String>,
    in_reply_to: Option<String>,
    subject: String,
    snippet: String,
    from_addr: String,
    bare_from: String,
    from_display_name: String,
    to_json: String,
    cc_json: String,
    recipient_headers_json: String,
    date_iso: String,
    list_sort_ts: i64,
    unread: bool,
    is_draft: bool,
    has_attachments: bool,
    attachments_json: String,
    list_unsubscribe_json: String,
}

const MAX_INLINE_CID_IMAGE_BYTES: usize = 1_048_576;
const MAX_INLINE_CID_TOTAL_BYTES: usize = 2_097_152;
const MAX_INLINE_CID_COUNT: usize = 64;

fn normalize_inline_raster_mime(mime: &str) -> Option<&'static str> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

#[derive(Default)]
struct InlineCidCollector {
    total_bytes: usize,
    images: HashMap<String, String>,
    pending_gmail: Vec<(String, &'static str, String)>,
}

impl InlineCidCollector {
    fn try_insert_bytes(&mut self, cid_raw: &str, mime: &'static str, bytes: &[u8]) -> bool {
        if bytes.is_empty()
            || bytes.len() > MAX_INLINE_CID_IMAGE_BYTES
            || self.images.len() >= MAX_INLINE_CID_COUNT
            || self.total_bytes.saturating_add(bytes.len()) > MAX_INLINE_CID_TOTAL_BYTES
        {
            return false;
        }
        let key = cid_raw.trim().trim_matches(['<', '>']).to_ascii_lowercase();
        if key.is_empty() || self.images.contains_key(&key) {
            return false;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        let data_uri = format!("data:{mime};base64,{}", BASE64_STD.encode(bytes));
        self.images.insert(key, data_uri);
        true
    }
}

fn decode_mime_part_raw_bytes_bounded(
    raw_body: &[u8],
    cte: &str,
    max_decoded_bytes: usize,
) -> Option<Vec<u8>> {
    if cte.eq_ignore_ascii_case("base64") {
        let max_b64 = (max_decoded_bytes / 3 + 2).saturating_mul(4);
        let compact: Vec<u8> = raw_body
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .take(max_b64 + 1)
            .collect();
        if compact.is_empty() || compact.len() > max_b64 {
            return None;
        }
        let decoded = BASE64_STD.decode(&compact).ok()?;
        (decoded.len() <= max_decoded_bytes).then_some(decoded)
    } else if cte.eq_ignore_ascii_case("quoted-printable") {
        let max_qp = max_decoded_bytes
            .saturating_mul(2)
            .max(MAX_INLINE_CID_TOTAL_BYTES);
        if raw_body.len() > max_qp {
            return None;
        }
        let decoded = decode_quoted_printable(raw_body);
        (decoded.len() <= max_decoded_bytes).then_some(decoded)
    } else {
        (raw_body.len() <= max_decoded_bytes).then(|| raw_body.to_vec())
    }
}

fn decode_mime_part_raw_bytes(raw_body: &[u8], cte: &str) -> Option<Vec<u8>> {
    decode_mime_part_raw_bytes_bounded(raw_body, cte, MAX_INLINE_CID_IMAGE_BYTES)
}

fn ensure_attachment_bytes_table(db: &rusqlite::Connection) {
    let _ = db.execute_batch(
        "CREATE TABLE IF NOT EXISTS attachment_bytes (
            account_id TEXT NOT NULL,
            email_id TEXT NOT NULL,
            attachment_id TEXT NOT NULL,
            filename TEXT,
            mime TEXT,
            data BLOB NOT NULL,
            PRIMARY KEY (account_id, email_id, attachment_id)
        );",
    );
}

fn upsert_attachment_bytes_batch(
    db: &rusqlite::Connection,
    account_id: &str,
    email_id: &str,
    items: &[DecodedAttachmentBytes],
) {
    if items.is_empty() || account_id.trim().is_empty() || email_id.trim().is_empty() {
        return;
    }
    ensure_attachment_bytes_table(db);
    let Ok(mut stmt) = db.prepare(
        "INSERT INTO main.attachment_bytes (account_id, email_id, attachment_id, filename, mime, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(account_id, email_id, attachment_id) DO UPDATE SET
             filename = COALESCE(NULLIF(excluded.filename, ''), main.attachment_bytes.filename),
             mime = COALESCE(NULLIF(excluded.mime, ''), main.attachment_bytes.mime),
             data = excluded.data",
    ) else {
        return;
    };
    for item in items {
        if item.attachment_id.is_empty() || item.data.len() > MAX_ATTACHMENT_BYTES_CACHE {
            continue;
        }
        let _ = stmt.execute(params![
            account_id,
            email_id,
            item.attachment_id,
            item.filename,
            item.mime,
            item.data,
        ]);
    }
}

fn percent_decode_cid(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn normalize_cid_key(token: &str) -> String {
    let raw = token.trim().trim_matches(['<', '>']);
    if raw.contains('%') {
        percent_decode_cid(raw)
            .trim()
            .trim_matches(['<', '>'])
            .to_ascii_lowercase()
    } else {
        raw.to_ascii_lowercase()
    }
}

fn lookup_cid_data_uri<'a>(
    images: &'a HashMap<String, String>,
    token: &str,
) -> Option<(String, &'a String)> {
    let exact = token.trim().trim_matches(['<', '>']).to_ascii_lowercase();
    if let Some(uri) = images.get(&exact) {
        return Some((exact, uri));
    }
    if token.contains('%') {
        let decoded = normalize_cid_key(token);
        return images.get(&decoded).map(|uri| (decoded, uri));
    }
    None
}

fn html_references_cid(html: &str, cid_lower: &str) -> bool {
    let lower_html = html.to_ascii_lowercase();
    lower_html.contains(&format!("cid:{cid_lower}"))
        || (cid_lower.contains('@')
            && lower_html.contains(&format!("cid:{}", cid_lower.replace('@', "%40"))))
}

fn replace_cid_images_in_html_tracking(
    html: &str,
    images: &HashMap<String, String>,
) -> (String, HashSet<String>) {
    let mut replaced_keys = HashSet::new();
    if images.is_empty() || html.is_empty() {
        return (html.to_owned(), replaced_keys);
    }
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut i = 0usize;
    let mut last_copied = 0usize;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].eq_ignore_ascii_case(b"cid:") {
            let valid_prefix = i == 0
                || matches!(
                    bytes[i - 1],
                    b'"' | b'\'' | b'=' | b'(' | b' ' | b'\t' | b'\r' | b'\n'
                );
            if valid_prefix {
                let tok_start = i + 4;
                let mut tok_end = tok_start;
                while tok_end < bytes.len()
                    && !matches!(
                        bytes[tok_end],
                        b'"' | b'\'' | b'>' | b')' | b' ' | b'\t' | b'\r' | b'\n'
                    )
                {
                    tok_end += 1;
                }
                if tok_end > tok_start {
                    let token = &html[tok_start..tok_end];
                    if let Some((canon_key, data_uri)) = lookup_cid_data_uri(images, token) {
                        out.push_str(&html[last_copied..i]);
                        out.push_str(data_uri);
                        replaced_keys.insert(canon_key);
                        last_copied = tok_end;
                        i = tok_end;
                        continue;
                    }
                }
            }
        }
        let ch_len = html[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    if last_copied == 0 {
        (html.to_owned(), replaced_keys)
    } else {
        out.push_str(&html[last_copied..]);
        (out, replaced_keys)
    }
}

fn replace_cid_images_in_html(html: &str, images: &HashMap<String, String>) -> String {
    replace_cid_images_in_html_tracking(html, images).0
}

fn html_has_unresolved_cid(html: &str, skipped_cids: &HashSet<String>) -> bool {
    if html.is_empty() {
        return false;
    }
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut in_tag = false;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            in_tag = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'>' {
            in_tag = false;
            i += 1;
            continue;
        }
        if (in_tag || (i >= 4 && bytes[i - 4..i].eq_ignore_ascii_case(b"url(")))
            && i + 4 < bytes.len()
            && bytes[i..i + 4].eq_ignore_ascii_case(b"cid:")
            && (i == 0
                || matches!(
                    bytes[i - 1],
                    b'"' | b'\'' | b'=' | b'(' | b' ' | b'\t' | b'\r' | b'\n'
                ))
        {
            let tok_start = i + 4;
            let mut tok_end = tok_start;
            while tok_end < bytes.len()
                && !matches!(
                    bytes[tok_end],
                    b'"' | b'\'' | b'>' | b')' | b' ' | b'\t' | b'\r' | b'\n'
                )
            {
                tok_end += 1;
            }
            if tok_end > tok_start {
                let canon = normalize_cid_key(&html[tok_start..tok_end]);
                if !canon.is_empty() && !skipped_cids.contains(&canon) {
                    return true;
                }
            }
            i = tok_end;
            continue;
        }
        let ch_len = html[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    false
}

fn extract_received_for_addresses(raw: &str) -> Vec<String> {
    let lower = raw.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 5 <= bytes.len() {
        if bytes[i..i + 3] == *b"for"
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && bytes[i + 3].is_ascii_whitespace()
        {
            let rest = raw[i + 4..].trim_start();
            let candidate = rest
                .split([';', '\r', '\n'])
                .next()
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim();
            let email = bare_address(candidate);
            if !email.is_empty() {
                out.push(email);
            }
        }
        i += 1;
    }
    out
}

fn dedup_capped_strings(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .take(100)
        .collect()
}

fn build_recipient_headers_json<'a, I>(headers: I) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut original_to = Vec::new();
    let mut delivered_to = Vec::new();
    let mut envelope_to = Vec::new();
    let mut list_post = Vec::new();
    let mut followup_to = Vec::new();
    let mut reply_to: Vec<Value> = Vec::new();
    let mut reply_seen = HashSet::new();
    let mut references = Vec::new();
    let mut refs_seen = HashSet::new();

    for (raw_name, val) in headers {
        let name = raw_name.trim();
        if name.eq_ignore_ascii_case("references") {
            for tok in val.split_whitespace() {
                let clean = tok.trim();
                if clean.starts_with('<')
                    && clean.ends_with('>')
                    && clean.len() > 2
                    && clean.len() <= 512
                    && !clean.chars().any(char::is_control)
                    && refs_seen.insert(clean.to_owned())
                {
                    references.push(clean.to_owned());
                    if references.len() >= 20 {
                        break;
                    }
                }
            }
        } else if name.eq_ignore_ascii_case("x-original-to") {
            for item in split_recipients(val) {
                let email = bare_address(&item);
                if !email.is_empty() {
                    original_to.push(email);
                }
            }
        } else if name.eq_ignore_ascii_case("delivered-to") {
            for item in split_recipients(val) {
                let email = bare_address(&item);
                if !email.is_empty() {
                    delivered_to.push(email);
                }
            }
        } else if name.eq_ignore_ascii_case("envelope-to")
            || name.eq_ignore_ascii_case("x-envelope-to")
        {
            for item in split_recipients(val) {
                let email = bare_address(&item);
                if !email.is_empty() {
                    envelope_to.push(email);
                }
            }
        } else if name.eq_ignore_ascii_case("received") {
            envelope_to.extend(extract_received_for_addresses(val));
        } else if name.eq_ignore_ascii_case("list-post") {
            for part in val.split(',') {
                let trimmed = part.trim().trim_matches(['<', '>']).trim();
                let addr_part = trimmed
                    .strip_prefix("mailto:")
                    .or_else(|| trimmed.strip_prefix("MAILTO:"))
                    .unwrap_or(trimmed);
                let without_query = addr_part.split('?').next().unwrap_or(addr_part).trim();
                let email = bare_address(without_query);
                if !email.is_empty() {
                    list_post.push(email);
                }
            }
        } else if name.eq_ignore_ascii_case("followup-to")
            || name.eq_ignore_ascii_case("mail-followup-to")
        {
            for item in split_recipients(val) {
                let email = bare_address(&item);
                if !email.is_empty() {
                    followup_to.push(email);
                }
            }
        } else if name.eq_ignore_ascii_case("reply-to") {
            for item in split_recipients(val) {
                if reply_to.len() >= 100 {
                    break;
                }
                let email = bare_address(&item);
                if !email.is_empty() && reply_seen.insert(email.clone()) {
                    let clean_name = extract_display_name(&item)
                        .replace(|ch: char| ch <= '\u{1f}' || ch == '\x7f', " ")
                        .trim()
                        .to_owned();
                    reply_to.push(json!({ "address": email, "name": clean_name }));
                }
            }
        }
    }

    json!({
        "originalTo": dedup_capped_strings(original_to),
        "deliveredTo": dedup_capped_strings(delivered_to),
        "envelopeTo": dedup_capped_strings(envelope_to),
        "replyTo": reply_to,
        "listPost": dedup_capped_strings(list_post),
        "followupTo": dedup_capped_strings(followup_to),
        "references": references,
    })
    .to_string()
}

fn unsub_safe_text(value: &str, max_utf16: usize) -> bool {
    value.encode_utf16().count() <= max_utf16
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

fn unsub_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(matches!(a, 0 | 10 | 127 | 224..=255)
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && (b == 0 && matches!(c, 0 | 2) || b == 168 || b == 88 && c == 99))
        || (a == 198 && (matches!(b, 18 | 19) || b == 51 && c == 100))
        || (a == 203 && b == 0 && c == 113))
}

fn unsub_public_host(host: url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(v4) => unsub_public_ipv4(v4),
        url::Host::Ipv6(v6) => {
            let [a, b, ..] = v6.segments();
            (0x2000..=0x3fff).contains(&a)
                && !(a == 0x2001 && (b <= 0x1ff || b == 0xdb8))
                && a != 0x2002
                && !(a == 0x3fff && b <= 0x0fff)
        }
        url::Host::Domain(domain) => {
            if let Ok(ip) = domain.parse::<Ipv4Addr>() {
                return unsub_public_ipv4(ip);
            }
            if domain.is_empty()
                || domain.len() > 253
                || domain.starts_with('.')
                || domain.ends_with('.')
                || !domain.split('.').all(|lbl| {
                    !lbl.is_empty()
                        && lbl.len() <= 63
                        && !lbl.starts_with('-')
                        && !lbl.ends_with('-')
                        && lbl.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
            {
                return false;
            }
            let Some((_, tld)) = domain.rsplit_once('.') else {
                return false;
            };
            tld.len() >= 2
                && tld.starts_with(|c: char| c.is_ascii_alphabetic())
                && !matches!(
                    tld.to_ascii_lowercase().as_str(),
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

fn unsub_percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hex_str = std::str::from_utf8(hex).ok()?;
            let val = u8::from_str_radix(hex_str, 16).ok()?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn unsub_component_encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            encoded.push(char::from(b));
        } else {
            let _ = write!(encoded, "%{b:02X}");
        }
    }
    encoded
}

fn unsub_has_bad_percent_escape(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let Some(hex) = bytes.get(i + 1..i + 3) else {
                return true;
            };
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return true;
            }
            let mut j = i;
            while bytes.get(j..j + 3) == Some(b"%25") {
                j += 3;
                if bytes.get(j) != Some(&b'%') {
                    break;
                }
            }
            if let Some(target_hex) = bytes.get(j + 1..j + 3) {
                if target_hex == b"7f"
                    || target_hex == b"5c"
                    || matches!(target_hex[0], b'0' | b'1')
                {
                    return true;
                }
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

fn unsub_mailto_uri(value: &str) -> Option<String> {
    let (to_raw, query) = value.split_once('?').unwrap_or((value, ""));
    let to = unsub_percent_decode(to_raw)?;
    let (local, host_raw) = to.split_once('@')?;
    let host = host_raw.to_ascii_lowercase();
    let dot_atom_ok = !local.is_empty()
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~-.".contains(&b));
    if to.len() > 254
        || local.len() > 64
        || !dot_atom_ok
        || !unsub_public_host(url::Host::Domain(&host))
    {
        return None;
    }
    let mut subject = None;
    let mut body = None;
    if !query.is_empty() {
        for field in query.split('&') {
            let (k_raw, v_raw) = field.split_once('=')?;
            let k = unsub_percent_decode(k_raw)?.to_ascii_lowercase();
            let v = unsub_percent_decode(v_raw)?;
            let (slot, max_len) = match k.as_str() {
                "subject" => (&mut subject, 512),
                "body" => (&mut body, 2048),
                _ => return None,
            };
            if slot.is_some() || !unsub_safe_text(&v, max_len) {
                return None;
            }
            *slot = Some(v);
        }
    }
    let mut out = format!("mailto:{}@{host}", unsub_component_encode(local));
    let mut sep = '?';
    for (k, v) in [("subject", subject), ("body", body)] {
        if let Some(val) = v {
            out.push_str(&format!("{sep}{k}={}", unsub_component_encode(&val)));
            sep = '&';
        }
    }
    (out.len() <= 4096).then_some(out)
}

fn unsub_safe_uri(raw: &str, allow_loopback: bool) -> Option<String> {
    if !unsub_safe_text(raw, 4096)
        || raw
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '\\' | '<' | '>' | '#'))
        || unsub_has_bad_percent_escape(raw)
    {
        return None;
    }
    let (scheme, value) = raw.split_once(':')?;
    if scheme.eq_ignore_ascii_case("mailto") {
        return unsub_mailto_uri(value);
    }
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = value.strip_prefix("//")?.split(['/', '?']).next()?;
    if authority.contains(['@', '%']) {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    let loopback_http = allow_loopback
        && parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "::1" | "[::1]"))
        && parsed.port().is_some();
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || (!loopback_http && (parsed.port().is_some() || !unsub_public_host(parsed.host()?)))
        || parsed.as_str().encode_utf16().count() > 4096
    {
        return None;
    }
    Some(parsed.into())
}

fn extract_list_unsubscribe_json_from_pairs<'a, I>(headers: I, allow_loopback: bool) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut unsub_vals: Vec<&str> = Vec::new();
    let mut post_vals: Vec<&str> = Vec::new();
    for (raw_name, val) in headers {
        let name = raw_name.trim();
        if name.eq_ignore_ascii_case("list-unsubscribe") {
            unsub_vals.push(val.trim());
        } else if name.eq_ignore_ascii_case("list-unsubscribe-post") {
            post_vals.push(val.trim());
        }
    }
    let empty = || "{\"version\":1,\"urls\":[],\"oneClick\":false}".to_owned();
    if unsub_vals.len() != 1 {
        return empty();
    }
    let mut clean = String::new();
    let mut depth = 0usize;
    let mut angle = false;
    let mut escaped = false;
    for ch in unsub_vals[0].chars() {
        if depth != 0 {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '(' {
                depth += 1;
                if depth > 5 {
                    return empty();
                }
            } else if ch == ')' {
                depth -= 1;
            }
            continue;
        }
        if !angle && ch == '(' {
            depth = 1;
            continue;
        }
        match ch {
            '<' if !angle => angle = true,
            '>' if angle => angle = false,
            '<' | '>' => return empty(),
            _ => {}
        }
        clean.push(ch);
    }
    if depth != 0 || angle {
        return empty();
    }
    let mut rest = clean.as_str();
    let mut candidates = Vec::new();
    while !rest.is_empty() {
        let Some((uri, suffix)) = rest
            .trim_start()
            .strip_prefix('<')
            .and_then(|s| s.split_once('>'))
        else {
            return empty();
        };
        if candidates.len() >= 8 {
            return empty();
        }
        candidates.push(uri.to_owned());
        let tail = suffix.trim_start();
        if tail.is_empty() {
            break;
        }
        let Some(next) = tail.strip_prefix(',') else {
            return empty();
        };
        if next.is_empty() {
            return empty();
        }
        rest = next;
    }
    let mut urls = Vec::new();
    for raw_uri in &candidates {
        if let Some(safe) = unsub_safe_uri(raw_uri, allow_loopback) {
            if !urls.contains(&safe) {
                urls.push(safe);
            }
        }
    }
    let one_click_post = post_vals.len() == 1 && post_vals[0] == "List-Unsubscribe=One-Click";
    let scheme_is = |uri: &str, expected: &str| {
        uri.split_once(':')
            .is_some_and(|(s, _)| s.eq_ignore_ascii_case(expected))
    };
    let one_click = one_click_post
        && ((candidates.iter().filter(|u| scheme_is(u, "https")).count() == 1
            && !candidates.iter().any(|u| scheme_is(u, "http"))
            && urls.iter().any(|u| u.starts_with("https:")))
            || (allow_loopback
                && candidates
                    .iter()
                    .filter(|u| u.starts_with("http://127.0.0.1:"))
                    .count()
                    == 1));
    json!({
        "version": 1,
        "urls": urls,
        "oneClick": one_click,
    })
    .to_string()
}

fn extract_cc_json<'a, I>(headers: I) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut cc_list = Vec::new();
    for (raw_name, val) in headers {
        if raw_name.trim().eq_ignore_ascii_case("cc") {
            cc_list.extend(split_recipients(val));
        }
    }
    serde_json::to_string(&cc_list).unwrap_or_else(|_| "[]".into())
}

fn extract_in_reply_to<'a, I>(headers: I) -> Option<String>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    headers
        .into_iter()
        .find(|(k, v)| k.trim().eq_ignore_ascii_case("in-reply-to") && !v.trim().is_empty())
        .map(|(_, v)| v.trim().to_owned())
}

fn read_sync_horizon_days(host: &dyn SpokeHost, payload: &Value) -> Option<u32> {
    let raw = payload["syncHorizonDays"].as_u64().or_else(|| {
        let dir = host.profile_dir()?;
        let bytes = read_bounded_regular_file(&dir.join("settings.json"), 1_048_576).ok()?;
        let parsed = serde_json::from_slice::<Value>(&bytes).ok()?;
        parsed["syncHorizonDays"].as_u64()
    });
    match raw {
        Some(0) | None => None,
        Some(n) => Some(u32::try_from(n).unwrap_or(u32::MAX)),
    }
}

fn parse_gmail_history_id(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        s.trim().to_owned()
    } else if let Some(n) = val.as_u64() {
        n.to_string()
    } else {
        String::new()
    }
}

fn max_history_id(a: &str, b: &str) -> String {
    match (a.trim().parse::<u64>(), b.trim().parse::<u64>()) {
        (Ok(na), Ok(nb)) => if nb > na { b } else { a }.trim().to_owned(),
        _ if !b.trim().is_empty() => b.trim().to_owned(),
        _ => a.trim().to_owned(),
    }
}

fn decode_gmail_base64url(encoded: &str) -> Option<Vec<u8>> {
    let compact: Vec<u8> = encoded
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if compact.is_empty() {
        return None;
    }
    URL_SAFE_NO_PAD
        .decode(&compact)
        .or_else(|_| URL_SAFE.decode(&compact))
        .or_else(|_| BASE64_STD.decode(&compact))
        .ok()
}

fn gmail_part_header<'a>(part: &'a Value, name: &str) -> &'a str {
    part["headers"]
        .as_array()
        .and_then(|arr| {
            arr.iter().find(|h| {
                h["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
        })
        .and_then(|h| h["value"].as_str())
        .unwrap_or("")
}

fn extract_gmail_mime_parts(
    part: &Value,
    decode_bodies: bool,
    depth: usize,
    text_out: &mut String,
    html_out: &mut String,
    attachments_out: &mut Vec<Value>,
) {
    extract_gmail_mime_parts_with_cid(
        part,
        decode_bodies,
        depth,
        text_out,
        html_out,
        attachments_out,
        None,
    );
}

fn extract_gmail_mime_parts_with_cid(
    part: &Value,
    decode_bodies: bool,
    depth: usize,
    text_out: &mut String,
    html_out: &mut String,
    attachments_out: &mut Vec<Value>,
    inline_cid: Option<&mut InlineCidCollector>,
) {
    extract_gmail_mime_parts_full(
        part,
        decode_bodies,
        depth,
        text_out,
        html_out,
        attachments_out,
        inline_cid,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn extract_gmail_mime_parts_full(
    part: &Value,
    decode_bodies: bool,
    depth: usize,
    text_out: &mut String,
    html_out: &mut String,
    attachments_out: &mut Vec<Value>,
    mut inline_cid: Option<&mut InlineCidCollector>,
    mut decoded_attachments_out: Option<&mut Vec<DecodedAttachmentBytes>>,
) {
    if depth > 16 || !part.is_object() {
        return;
    }
    let mime_raw = part["mimeType"].as_str().unwrap_or("").trim();
    let mime_lower = mime_raw.to_ascii_lowercase();
    if mime_lower.starts_with("multipart/") {
        if let Some(children) = part["parts"].as_array() {
            for child in children {
                extract_gmail_mime_parts_full(
                    child,
                    decode_bodies,
                    depth + 1,
                    text_out,
                    html_out,
                    attachments_out,
                    inline_cid.as_deref_mut(),
                    decoded_attachments_out.as_deref_mut(),
                );
            }
        }
        return;
    }

    let ct_header = gmail_part_header(part, "Content-Type");
    let cd_header = gmail_part_header(part, "Content-Disposition");
    let cid_header = gmail_part_header(part, "Content-ID");
    let cid_clean = cid_header.trim().trim_matches(['<', '>']);
    let disp_type = cd_header
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let raw_filename = part["filename"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| extract_header_param(cd_header, "filename"))
        .or_else(|| extract_header_param(ct_header, "name"))
        .map(|f| decode_header_value(&f))
        .unwrap_or_default();
    let attachment_id = part["body"]["attachmentId"]
        .as_str()
        .map(str::trim)
        .unwrap_or("");
    let part_id = part["partId"].as_str().map(str::trim).unwrap_or("");
    let body_size = part["body"]["size"].as_i64().unwrap_or(0).max(0);

    if decode_bodies && !cid_clean.is_empty() {
        if let Some(norm_mime) = normalize_inline_raster_mime(&mime_lower) {
            if let Some(ref mut collector) = inline_cid {
                if let Some(encoded) = part["body"]["data"].as_str().filter(|s| !s.is_empty()) {
                    if let Some(raw_bytes) = decode_gmail_base64url(encoded) {
                        let _ = collector.try_insert_bytes(cid_clean, norm_mime, &raw_bytes);
                    }
                } else if !attachment_id.is_empty()
                    && usize::try_from(body_size).unwrap_or(usize::MAX)
                        <= MAX_INLINE_CID_IMAGE_BYTES
                {
                    collector.pending_gmail.push((
                        cid_clean.to_ascii_lowercase(),
                        norm_mime,
                        attachment_id.to_owned(),
                    ));
                }
            }
        }
    }

    let is_attachment = disp_type == "attachment"
        || !attachment_id.is_empty()
        || (!raw_filename.is_empty()
            && (disp_type != "inline" || !mime_lower.starts_with("text/")));

    if is_attachment {
        let stable_id = if !part_id.is_empty() {
            part_id.to_owned()
        } else if !attachment_id.is_empty() {
            attachment_id.to_owned()
        } else {
            format!("att-{}", attachments_out.len() + 1)
        };
        let filename = if raw_filename.is_empty() {
            "attachment".to_owned()
        } else {
            raw_filename
        };
        let mime_eff = if mime_lower.is_empty() {
            "application/octet-stream"
        } else {
            mime_lower.as_str()
        };
        if decode_bodies {
            if let Some(ref mut out_vec) = decoded_attachments_out {
                if let Some(encoded) = part["body"]["data"].as_str().filter(|s| !s.is_empty()) {
                    if let Some(raw_bytes) = decode_gmail_base64url(encoded) {
                        if raw_bytes.len() <= MAX_ATTACHMENT_BYTES_CACHE {
                            out_vec.push(DecodedAttachmentBytes {
                                attachment_id: stable_id.clone(),
                                filename: filename.clone(),
                                mime: mime_eff.to_owned(),
                                data: raw_bytes,
                            });
                        }
                    }
                }
            }
        }
        let mut att = json!({
            "id": stable_id,
            "partId": part_id,
            "filename": filename,
            "mimeType": mime_eff,
            "size": body_size,
            "disposition": if disp_type.is_empty() { "attachment" } else { &disp_type },
        });
        if !attachment_id.is_empty() {
            att["attachmentId"] = json!(attachment_id);
            att["providerAttachmentId"] = json!(attachment_id);
        }
        if !cid_clean.is_empty() {
            att["contentId"] = json!(cid_clean);
        }
        attachments_out.push(att);
        return;
    }

    if decode_bodies
        && (mime_lower == "text/plain" || mime_lower == "text/html" || mime_lower.is_empty())
    {
        if let Some(encoded) = part["body"]["data"].as_str().filter(|s| !s.is_empty()) {
            if let Some(raw_bytes) = decode_gmail_base64url(encoded) {
                let charset = extract_header_param(ct_header, "charset").unwrap_or_default();
                let decoded = decode_charset_bytes(&raw_bytes, &charset);
                if mime_lower == "text/html" {
                    if html_out.is_empty() {
                        *html_out = decoded;
                    }
                } else if text_out.is_empty() {
                    *text_out = decoded;
                }
            }
        }
    }

    if let Some(children) = part["parts"].as_array() {
        for child in children {
            extract_gmail_mime_parts_full(
                child,
                decode_bodies,
                depth + 1,
                text_out,
                html_out,
                attachments_out,
                inline_cid.as_deref_mut(),
                decoded_attachments_out.as_deref_mut(),
            );
        }
    }
}

fn gmail_system_label_for_well_known(well_known: Option<&str>) -> Option<&'static str> {
    match well_known
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "inbox" => Some("INBOX"),
        "sentitems" | "sent" => Some("SENT"),
        "drafts" => Some("DRAFT"),
        "deleteditems" | "trash" => Some("TRASH"),
        "junkemail" | "spam" => Some("SPAM"),
        _ => None,
    }
}

fn is_gmail_system_label_id(id: &str) -> bool {
    matches!(id, "INBOX" | "SENT" | "DRAFT" | "TRASH" | "SPAM")
}

const MAX_GMAIL_BOOTSTRAP_PAGES_PER_SYNC: usize = 4;
const MAX_GMAIL_HISTORY_PAGES_PER_SYNC: usize = 10;
const MAX_SYNC_TOTAL_DEADLINE: Duration = Duration::from_secs(25);
const MAX_ON_DEMAND_BODY_BYTES: usize = 3 * 1024 * 1024;
const GMAIL_SYNC_DETAIL_FIELDS: &str = "id,threadId,historyId,internalDate,labelIds,snippet,payload(partId,mimeType,filename,headers,body(size,attachmentId),parts(partId,mimeType,filename,headers,body(size,attachmentId),parts(partId,mimeType,filename,headers,body(size,attachmentId),parts(partId,mimeType,filename,headers,body(size,attachmentId),parts(partId,mimeType,filename,headers,body(size,attachmentId))))))";

fn effective_sync_deadline_for_payload(
    overrides: &TestLoopbackEndpoints,
    is_loopback: bool,
    payload: Option<&Value>,
) -> Duration {
    if is_loopback {
        if let Some(ms) = overrides.sync_deadline_ms {
            return Duration::from_millis(ms);
        }
    }
    if let Some(ms) = payload
        .and_then(|p| p.get("syncDeadlineMs"))
        .and_then(Value::as_u64)
        .filter(|&ms| ms > 0)
    {
        return Duration::from_millis(ms.min(MAX_SYNC_TOTAL_DEADLINE.as_millis() as u64));
    }
    MAX_SYNC_TOTAL_DEADLINE
}

#[allow(clippy::too_many_arguments)]
fn fetch_gmail_json_with_auth_retry(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    key: &str,
    blob: &mut StoredGrantBlob,
    overrides: &TestLoopbackEndpoints,
    session: &HttpSession,
    refreshed_401: &mut bool,
    url: &str,
    op_label: &str,
) -> Result<(u16, Option<Value>), SyncError> {
    fetch_gmail_json_with_auth_retry_bounded(
        host,
        db,
        account,
        key,
        blob,
        overrides,
        session,
        refreshed_401,
        url,
        op_label,
        MAX_HTTP_BODY_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
fn fetch_gmail_json_with_auth_retry_bounded(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    key: &str,
    blob: &mut StoredGrantBlob,
    overrides: &TestLoopbackEndpoints,
    session: &HttpSession,
    refreshed_401: &mut bool,
    url: &str,
    op_label: &str,
    max_body_bytes: usize,
) -> Result<(u16, Option<Value>), SyncError> {
    loop {
        let attempt = session.block_on(async {
            let client = session.client();
            let resp = client
                .get(url)
                .bearer_auth(&blob.access_token)
                .send()
                .await
                .map_err(|_| {
                    (
                        0u16,
                        SyncError::new("provider_unavailable", format!("{op_label} failed.")),
                    )
                })?;
            let st = resp.status().as_u16();
            if st == 404 {
                return Ok((404u16, None));
            }
            if !resp.status().is_success() {
                return Err((
                    st,
                    SyncError::sync(format!("{op_label} failed (HTTP {st}).")),
                ));
            }
            let txt = read_bounded_text(resp, max_body_bytes).await.map_err(|_| {
                (
                    0u16,
                    SyncError::sync(format!("{op_label} response exceeded size limit.")),
                )
            })?;
            let parsed = serde_json::from_str::<Value>(&txt).map_err(|_| {
                (
                    0u16,
                    SyncError::sync(format!("Gmail returned invalid JSON for {op_label}.")),
                )
            })?;
            Ok((st, Some(parsed)))
        });
        match attempt {
            Ok(v) => return Ok(v),
            Err((401, _)) if !*refreshed_401 => {
                *refreshed_401 = true;
                *blob = force_refresh_oauth_token_with_session(
                    host,
                    db,
                    account,
                    key,
                    blob,
                    &blob.access_token,
                    overrides,
                    Some(session),
                )
                .map_err(|err| SyncError::from_error_value(&err))?;
            }
            Err((401, _)) => {
                set_auth_error(db, &account.id, Some(REAUTH_PROMPT));
                return Err(SyncError::new("needs_auth", REAUTH_PROMPT));
            }
            Err((403, _)) => {
                return Err(SyncError::new(
                    "scope_missing",
                    "Gmail permissions are missing. Reconnect this mailbox.",
                ));
            }
            Err((429, _)) => {
                return Err(SyncError::new(
                    "rate_limited",
                    format!("{op_label} failed (HTTP 429)."),
                ));
            }
            Err((st, _)) if st == 408 || st >= 500 => {
                return Err(SyncError::new(
                    "provider_unavailable",
                    format!("{op_label} failed (HTTP {st})."),
                ));
            }
            Err((_, e)) => return Err(e),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_gmail_message_detail_with_retry(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    key: &str,
    blob: &mut StoredGrantBlob,
    overrides: &TestLoopbackEndpoints,
    session: &HttpSession,
    refreshed_401: &mut bool,
    base: &str,
    gid: &str,
    format_param: &str,
    fields_param: Option<&str>,
    max_body_bytes: usize,
    is_loopback: bool,
) -> Result<Option<Value>, SyncError> {
    let detail_url = {
        let mut url = Url::parse(&format!("{base}/messages/{gid}"))
            .map_err(|_| SyncError::sync("Invalid Gmail message URL."))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("format", format_param);
            if let Some(fields) = fields_param.filter(|s| !s.is_empty()) {
                qp.append_pair("fields", fields);
            }
        }
        url.to_string()
    };
    let mut attempt_idx = 0usize;
    loop {
        let attempt = session.block_on(async {
            let client = session.client();
            let resp = client
                .get(&detail_url)
                .bearer_auth(&blob.access_token)
                .send()
                .await
                .map_err(|_| (0u16, true))?;
            let st = resp.status().as_u16();
            if st == 404 {
                return Ok(None);
            }
            if !resp.status().is_success() {
                let retryable = st == 429 || st == 408 || st >= 500;
                return Err((st, retryable));
            }
            let txt = read_bounded_text(resp, max_body_bytes)
                .await
                .map_err(|_| (413u16, false))?;
            let parsed = serde_json::from_str::<Value>(&txt).map_err(|_| (0u16, false))?;
            Ok(Some(parsed))
        });
        match attempt {
            Ok(v) => return Ok(v),
            Err((401, _)) if !*refreshed_401 => {
                *refreshed_401 = true;
                *blob = force_refresh_oauth_token_with_session(
                    host,
                    db,
                    account,
                    key,
                    blob,
                    &blob.access_token,
                    overrides,
                    Some(session),
                )
                .map_err(|err| SyncError::from_error_value(&err))?;
            }
            Err((401, _)) => {
                set_auth_error(db, &account.id, Some(REAUTH_PROMPT));
                return Err(SyncError::new("needs_auth", REAUTH_PROMPT));
            }
            Err((403, _)) => {
                return Err(SyncError::new(
                    "scope_missing",
                    "Gmail permissions are missing. Reconnect this mailbox.",
                ));
            }
            Err((413, _)) => {
                return Err(SyncError::new(
                    "source-limit",
                    "Gmail message exceeded the 3 MiB download limit.",
                ));
            }
            Err((st, true)) if attempt_idx < 2 => {
                let backoff_ms = if is_loopback {
                    10 * (attempt_idx as u64 + 1)
                } else {
                    100 * (attempt_idx as u64 + 1)
                };
                std::thread::sleep(Duration::from_millis(backoff_ms));
                attempt_idx += 1;
                let _ = st;
            }
            Err((st, _)) => {
                return Err(SyncError::new(
                    "provider_unavailable",
                    format!("Gmail message fetch failed (HTTP {st})."),
                ));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
struct ImapActionCandidate {
    action_id: String,
    src_folder: String,
    src_uid: i64,
    src_uv: i64,
}

fn load_unreconciled_imap_candidates(
    conn: &rusqlite::Connection,
    account_id: &str,
) -> Vec<ImapActionCandidate> {
    if !table_exists(conn, "mail_actions") {
        return Vec::new();
    }
    let cols = table_columns(conn, "mail_actions");
    if !cols.contains("receipt") {
        return Vec::new();
    }
    let has_source = cols.contains("source_json");
    let has_reconciled = cols.contains("reconciled_at");
    let has_msgs = table_exists(conn, "messages");
    let source_expr = if has_source {
        "COALESCE(ma.source_json, '{}')"
    } else {
        "'{}'"
    };
    let rec_filter = if has_reconciled {
        "AND COALESCE(ma.reconciled_at, 0) = 0"
    } else {
        ""
    };
    let sql = if has_msgs {
        format!(
            "SELECT ma.id, {source_expr}, COALESCE(m.folder_path, ''), COALESCE(m.uid, 0), COALESCE(m.uid_validity, 0)
             FROM mail_actions ma
             LEFT JOIN messages m ON m.id = ma.message_id
             WHERE ma.account_id = ?1 AND ma.phase = 'closed' AND ma.receipt IN ('unknown', 'superseded') {rec_filter}"
        )
    } else {
        format!(
            "SELECT ma.id, {source_expr}, '', 0, 0
             FROM mail_actions ma
             WHERE ma.account_id = ?1 AND ma.phase = 'closed' AND ma.receipt IN ('unknown', 'superseded') {rec_filter}"
        )
    };
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([account_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3).unwrap_or(0),
            r.get::<_, i64>(4).unwrap_or(0),
        ))
    }) else {
        return Vec::new();
    };
    rows.flatten()
        .map(|(action_id, src_raw, msg_fp, msg_uid, msg_uv)| {
            let src: Value = serde_json::from_str(&src_raw).unwrap_or(Value::Null);
            let src_folder = src
                .get("folderPath")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&msg_fp)
                .to_owned();
            let src_uid = src
                .get("uid")
                .and_then(Value::as_i64)
                .filter(|&u| u > 0)
                .unwrap_or(msg_uid);
            let src_uv = src
                .get("uidValidity")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
                .unwrap_or(msg_uv);
            ImapActionCandidate {
                action_id,
                src_folder,
                src_uid,
                src_uv,
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn probe_unreconciled_gmail_gids(
    host: &mut dyn SpokeHost,
    db: &mut rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
    key: &str,
    blob: &mut StoredGrantBlob,
    overrides: &TestLoopbackEndpoints,
    session: &HttpSession,
    refreshed_401: &mut bool,
    base: &str,
    is_loopback: bool,
    listed_gids: &mut HashSet<String>,
    deleted_gids: &mut Vec<String>,
    details: &mut Vec<(String, Value)>,
) {
    let probe_gids = crate::storage::load_unreconciled_gmail_probe_gids(db, &account.id, folder_id);
    for gid in probe_gids {
        if listed_gids.contains(&gid) || deleted_gids.iter().any(|d| d == &gid) {
            continue;
        }
        match fetch_gmail_message_detail_with_retry(
            host,
            db,
            account,
            key,
            blob,
            overrides,
            session,
            refreshed_401,
            base,
            &gid,
            "full",
            Some(GMAIL_SYNC_DETAIL_FIELDS),
            MAX_HTTP_BODY_BYTES,
            is_loopback,
        ) {
            Ok(Some(detail)) => {
                listed_gids.insert(gid.clone());
                details.push((gid, detail));
            }
            Ok(None) => {
                deleted_gids.push(gid);
            }
            Err(_) => {}
        }
    }
}

fn persist_gmail_details_batch(
    db: &mut rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
    label_id: &str,
    is_all_mail: bool,
    complete_list: bool,
    listed_gids: &HashSet<String>,
    deleted_gids: Vec<String>,
    details: Vec<(String, Value)>,
    overrides: &TestLoopbackEndpoints,
) -> Result<(), SyncError> {
    let uid_validity = account.gmail_generation.unwrap_or(1);
    let mut rows: Vec<OwnedSyncedRow> = Vec::with_capacity(details.len());
    let mut excluded_gids: Vec<String> = deleted_gids;
    let mut label_updates: Vec<(String, String)> = Vec::with_capacity(details.len());
    for (gid, detail) in details {
        let detail_labels: Option<Vec<String>> = detail["labelIds"].as_array().map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
        if let Some(ref labels) = detail_labels {
            label_updates.push((gid.clone(), json!(labels).to_string()));
            let has_trash_or_spam = labels.iter().any(|l| l == "TRASH" || l == "SPAM");
            let belongs = if is_all_mail {
                !has_trash_or_spam
            } else if label_id == "TRASH" || label_id == "SPAM" {
                labels.iter().any(|l| l == label_id)
            } else {
                labels.iter().any(|l| l == label_id) && !has_trash_or_spam
            };
            if !belongs {
                excluded_gids.push(gid);
                continue;
            }
        }
        let headers_arr = detail["payload"]["headers"].as_array();
        let header_pairs: Vec<(&str, &str)> = headers_arr
            .map(|arr| {
                arr.iter()
                    .filter_map(|h| Some((h["name"].as_str()?, h["value"].as_str()?)))
                    .collect()
            })
            .unwrap_or_default();
        let header = |name: &str| -> String {
            header_pairs
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map_or("", |(_, v)| *v)
                .to_owned()
        };
        let subject = decode_header_value(&header("Subject"));
        let from_addr = decode_header_value(&header("From"));
        let to_addr = decode_header_value(&header("To"));
        let rfc_id = header("Message-ID");
        let in_reply_to = extract_in_reply_to(header_pairs.iter().copied());
        let cc_json = extract_cc_json(header_pairs.iter().copied());
        let recipient_headers_json = build_recipient_headers_json(header_pairs.iter().copied());
        let list_unsubscribe_json = extract_list_unsubscribe_json_from_pairs(
            header_pairs.iter().copied(),
            overrides.dkim_verify_port.is_some(),
        );
        let snippet = detail["snippet"].as_str().unwrap_or("").to_owned();
        let thread_id = detail["threadId"].as_str().unwrap_or(&gid).to_owned();
        let ts = detail["internalDate"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or_else(|| effective_now_ms(overrides));
        let unread = detail_labels
            .as_ref()
            .is_some_and(|arr| arr.iter().any(|l| l == "UNREAD"));
        let is_draft = detail_labels
            .as_ref()
            .is_some_and(|arr| arr.iter().any(|l| l == "DRAFT"))
            || label_id == "DRAFT";
        let bare_from = bare_address(&from_addr);
        let from_display_name = extract_display_name(&from_addr);
        let to_json = serde_json::to_string(&if to_addr.is_empty() {
            Vec::<String>::new()
        } else {
            split_recipients(&to_addr)
        })
        .unwrap_or_else(|_| "[]".into());
        let date_iso = now_iso_utc(ts);
        let row_id = format!("{}:{gid}", account.id);

        let mut _unused_text = String::new();
        let mut _unused_html = String::new();
        let mut attachments = Vec::new();
        extract_gmail_mime_parts(
            &detail["payload"],
            false,
            0,
            &mut _unused_text,
            &mut _unused_html,
            &mut attachments,
        );
        let has_attachments = !attachments.is_empty();
        let attachments_json =
            serde_json::to_string(&attachments).unwrap_or_else(|_| "[]".to_owned());

        rows.push(OwnedSyncedRow {
            id: row_id,
            gid,
            uid: ts.abs() % 1_000_000_000,
            uid_validity,
            thread_id,
            rfc_id: (!rfc_id.is_empty()).then_some(rfc_id),
            in_reply_to,
            subject,
            snippet,
            from_addr,
            bare_from,
            from_display_name,
            to_json,
            cc_json,
            recipient_headers_json,
            date_iso,
            list_sort_ts: ts,
            unread,
            is_draft,
            has_attachments,
            attachments_json,
            list_unsubscribe_json,
        });
    }

    let batch: Vec<SyncedMessage<'_>> = rows
        .iter()
        .map(|row| SyncedMessage {
            id: &row.id,
            account_id: &account.id,
            folder_path: folder_id,
            uid: row.uid,
            uid_validity: row.uid_validity,
            thread_id: &row.thread_id,
            rfc_message_id: row.rfc_id.as_deref(),
            in_reply_to: row.in_reply_to.as_deref(),
            subject: &row.subject,
            snippet: &row.snippet,
            from_addr: &row.from_addr,
            from_address: &row.bare_from,
            from_display_name: &row.from_display_name,
            to_json: &row.to_json,
            cc_json: &row.cc_json,
            recipient_headers_json: &row.recipient_headers_json,
            date_iso: &row.date_iso,
            list_sort_ts: row.list_sort_ts,
            unread: row.unread,
            is_draft: row.is_draft,
            text_body: Some(&row.snippet),
            html_body: None,
            has_attachments: row.has_attachments,
            attachments_json: Some(&row.attachments_json),
            body_complete: false,
            gmail_id: Some(&row.gid),
            list_unsubscribe_json: Some(&row.list_unsubscribe_json),
        })
        .collect();

    reconcile_gmail_folder_sync(
        db,
        &account.id,
        folder_id,
        label_id,
        is_all_mail,
        complete_list,
        listed_gids,
        &excluded_gids,
        &label_updates,
        &batch,
    )
    .map_err(|_| SyncError::sync("Could not persist synced messages."))?;
    Ok(())
}

fn sync_gmail_folder(
    host: &mut dyn SpokeHost,
    db: &mut rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
    payload: &Value,
) -> Result<FolderSyncOutcome, SyncError> {
    ensure_folder_sync_columns(db);
    ensure_messages_sync_columns(db);
    let overrides = TestLoopbackEndpoints::from_env();
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
    let mut blob = blob_opt.ok_or_else(|| {
        set_auth_error(db, &account.id, Some(REAUTH_PROMPT));
        SyncError::new("needs_auth", "Gmail credentials are unavailable.")
    })?;
    let is_loopback = overrides
        .gmail_port
        .or(overrides.api_port)
        .or(overrides.token_port)
        .is_some();
    let session = HttpSession::new(Duration::from_secs(15), Policy::none(), !is_loopback)
        .map_err(|_| SyncError::sync("HTTP client error."))?;
    blob = ensure_fresh_oauth_token_with_session(
        host,
        db,
        account,
        &key,
        &blob,
        &overrides,
        Some(&session),
    )
    .map_err(|err| SyncError::from_error_value(&err))?;

    let base = if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
        format!("http://127.0.0.1:{port}/gmail/v1/users/me")
    } else {
        "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
    };
    let folder = folders_for(db, &account.id)
        .into_iter()
        .find(|f| f.path == folder_id);
    let is_all_mail = folder.as_ref().is_some_and(|f| {
        f.well_known.as_deref() == Some("all") || f.provider_id.as_deref() == Some("__gmail_all__")
    });
    let mut refreshed_401 = false;
    let mut resolved_from_labels = false;
    let label_id = if is_all_mail {
        "__gmail_all__".to_owned()
    } else if let Some(pid) = folder
        .as_ref()
        .and_then(|f| f.provider_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        pid.to_owned()
    } else if let Some(sys) = folder
        .as_ref()
        .and_then(|f| gmail_system_label_for_well_known(f.well_known.as_deref()))
    {
        sys.to_owned()
    } else if folder.is_none() && is_gmail_system_label_id(folder_id) {
        folder_id.to_owned()
    } else if folder.is_some() {
        let labels_url = format!("{base}/labels");
        let (_, labels_opt) = fetch_gmail_json_with_auth_retry(
            host,
            db,
            account,
            &key,
            &mut blob,
            &overrides,
            &session,
            &mut refreshed_401,
            &labels_url,
            "Gmail label lookup",
        )?;
        let labels_json =
            labels_opt.ok_or_else(|| SyncError::sync("Gmail label list was missing."))?;
        let arr = labels_json["labels"]
            .as_array()
            .ok_or_else(|| SyncError::sync("Gmail label list was missing."))?;
        let exact: Vec<String> = arr
            .iter()
            .filter(|item| item["name"].as_str() == Some(folder_id))
            .filter_map(|item| item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()))
            .map(str::to_owned)
            .collect();
        let resolved = if exact.len() == 1 {
            exact.into_iter().next().unwrap()
        } else {
            let ci: Vec<String> = arr
                .iter()
                .filter(|item| {
                    item["name"]
                        .as_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case(folder_id))
                })
                .filter_map(|item| item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()))
                .map(str::to_owned)
                .collect();
            if ci.len() == 1 {
                ci.into_iter().next().unwrap()
            } else {
                return Err(SyncError::sync("This cached folder is not available from Gmail. Refresh the folder list; cached mail was retained."));
            }
        };
        resolved_from_labels = true;
        resolved
    } else {
        return Err(SyncError::sync("This cached folder is not available from Gmail. Refresh the folder list; cached mail was retained."));
    };
    if resolved_from_labels {
        set_folder_provider_id(db, &account.id, folder_id, &label_id);
    }

    ensure_gmail_sync_table(db);
    let mut sync_state = load_gmail_folder_sync_state(db, &account.id, folder_id);
    let horizon_days = read_sync_horizon_days(host, payload);
    let now_ts = effective_now_ms(&overrides);
    let sync_started = Instant::now();
    let sync_deadline = effective_sync_deadline_for_payload(&overrides, is_loopback, Some(payload));
    let background_single_batch = payload["background"].as_bool() == Some(true);
    let is_inbox_folder = folder_id.eq_ignore_ascii_case("INBOX");
    let mut new_inbox_arrivals: Vec<InboxArrival> = Vec::new();

    if gmail_needs_rebootstrap(sync_state.stored_horizon(), horizon_days, None) {
        sync_state.page_token.clear();
        sync_state.initial_sync_done = false;
        sync_state.history_id.clear();
        sync_state.horizon_days = horizon_days;
        sync_state.has_stored_horizon = true;
    }

    // 1. Incremental history.list path when initial bootstrap completed and historyId is known.
    if sync_state.initial_sync_done && !sync_state.history_id.is_empty() {
        let mut hist_page_token = sync_state.page_token.clone();
        let mut hist_expired = false;
        let max_hist_pages = if background_single_batch {
            1
        } else {
            MAX_GMAIL_HISTORY_PAGES_PER_SYNC
        };
        for _ in 0..max_hist_pages {
            if sync_started.elapsed() >= sync_deadline {
                break;
            }
            let hist_url = {
                let mut url = Url::parse(&format!("{base}/history"))
                    .map_err(|_| SyncError::sync("Invalid Gmail history URL."))?;
                let mut qp = url.query_pairs_mut();
                qp.append_pair("startHistoryId", &sync_state.history_id);
                if !is_all_mail {
                    qp.append_pair("labelId", &label_id);
                }
                if !hist_page_token.is_empty() {
                    qp.append_pair("pageToken", &hist_page_token);
                }
                drop(qp);
                url.to_string()
            };
            let (st, hist_opt) = fetch_gmail_json_with_auth_retry(
                host,
                db,
                account,
                &key,
                &mut blob,
                &overrides,
                &session,
                &mut refreshed_401,
                &hist_url,
                "Gmail history sync",
            )?;
            if st == 404
                && gmail_needs_rebootstrap(
                    sync_state.stored_horizon(),
                    horizon_days,
                    Some("history_expired"),
                )
            {
                sync_state.history_id.clear();
                sync_state.page_token.clear();
                sync_state.initial_sync_done = false;
                hist_expired = true;
                save_gmail_folder_sync_state(db, &account.id, folder_id, &sync_state, now_ts);
                break;
            }
            let hist_json =
                hist_opt.ok_or_else(|| SyncError::sync("Gmail history response missing."))?;
            let page_history_id = parse_gmail_history_id(&hist_json["historyId"]);
            let next_page_token = hist_json["nextPageToken"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_owned();

            let mut to_fetch_order = Vec::new();
            let mut to_fetch_seen = HashSet::new();
            let mut added_gids = HashSet::new();
            let mut deleted_set = HashSet::new();
            if let Some(records) = hist_json["history"].as_array() {
                for rec in records {
                    if let Some(items) = rec["messagesAdded"].as_array() {
                        for item in items {
                            if let Some(gid) = item["message"]["id"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                added_gids.insert(gid.to_owned());
                            }
                        }
                    }
                    for key_name in ["messagesAdded", "labelsAdded", "labelsRemoved"] {
                        if let Some(items) = rec[key_name].as_array() {
                            for item in items {
                                if let Some(gid) = item["message"]["id"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    deleted_set.remove(gid);
                                    if to_fetch_seen.insert(gid.to_owned()) {
                                        to_fetch_order.push(gid.to_owned());
                                    }
                                }
                            }
                        }
                    }
                    if let Some(items) = rec["messagesDeleted"].as_array() {
                        for item in items {
                            if let Some(gid) = item["message"]["id"]
                                .as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                added_gids.remove(gid);
                                deleted_set.insert(gid.to_owned());
                            }
                        }
                    }
                }
            }
            to_fetch_order.retain(|gid| !deleted_set.contains(gid));
            let prior_known_gids: HashSet<String> = if is_inbox_folder
                && !added_gids.is_empty()
                && table_exists(db, "messages")
            {
                let mcols = table_columns(db, "messages");
                if mcols.contains("gmail_id") {
                    added_gids
                            .iter()
                            .filter(|gid| {
                                db.query_row(
                                    "SELECT 1 FROM messages WHERE account_id = ?1 AND gmail_id = ?2 LIMIT 1",
                                    params![account.id, gid.as_str()],
                                    |_| Ok(1),
                                )
                                .optional()
                                .unwrap_or(None)
                                .is_some()
                            })
                            .cloned()
                            .collect()
                } else {
                    HashSet::new()
                }
            } else {
                HashSet::new()
            };

            let total_to_fetch = to_fetch_order.len();
            let mut committed_ok = 0usize;
            let mut details = Vec::with_capacity(total_to_fetch);
            let mut deleted_gids: Vec<String> = deleted_set.into_iter().collect();
            let mut listed_gids = HashSet::new();
            let mut last_fetch_err: Option<SyncError> = None;
            let mut arrival_received_ms: HashMap<String, i64> = HashMap::new();

            for gid in to_fetch_order {
                match fetch_gmail_message_detail_with_retry(
                    host,
                    db,
                    account,
                    &key,
                    &mut blob,
                    &overrides,
                    &session,
                    &mut refreshed_401,
                    &base,
                    &gid,
                    "full",
                    Some(GMAIL_SYNC_DETAIL_FIELDS),
                    MAX_HTTP_BODY_BYTES,
                    is_loopback,
                ) {
                    Ok(Some(detail)) => {
                        if is_inbox_folder
                            && added_gids.contains(&gid)
                            && !prior_known_gids.contains(&gid)
                        {
                            if let Some(ms) = detail["internalDate"]
                                .as_str()
                                .and_then(|s| s.parse::<i64>().ok())
                                .filter(|&ts| ts > 0)
                            {
                                arrival_received_ms.insert(gid.clone(), ms);
                            }
                        }
                        listed_gids.insert(gid.clone());
                        details.push((gid, detail));
                        committed_ok += 1;
                    }
                    Ok(None) => {
                        deleted_gids.push(gid);
                        committed_ok += 1;
                    }
                    Err(err) => {
                        last_fetch_err = Some(err);
                    }
                }
            }

            if next_page_token.is_empty() {
                probe_unreconciled_gmail_gids(
                    host,
                    db,
                    account,
                    folder_id,
                    &key,
                    &mut blob,
                    &overrides,
                    &session,
                    &mut refreshed_401,
                    &base,
                    is_loopback,
                    &mut listed_gids,
                    &mut deleted_gids,
                    &mut details,
                );
            }

            persist_gmail_details_batch(
                db,
                account,
                folder_id,
                &label_id,
                is_all_mail,
                false,
                &listed_gids,
                deleted_gids,
                details,
                &overrides,
            )?;

            if is_inbox_folder && !arrival_received_ms.is_empty() && table_exists(db, "messages") {
                for (gid, recv_ms) in arrival_received_ms {
                    if let Ok(Some((msg_id, from_disp, from_addr, subj, snip))) = db
                        .query_row(
                            "SELECT id, COALESCE(from_display_name, ''), COALESCE(from_addr, ''),
                                    COALESCE(subject, ''), COALESCE(snippet, '')
                             FROM messages
                             WHERE account_id = ?1 AND folder_path = ?2 AND gmail_id = ?3
                               AND COALESCE(unread, 0) != 0
                               AND COALESCE(is_draft, 0) = 0
                               AND COALESCE(draft_pending, 0) = 0
                             ORDER BY rowid ASC LIMIT 1",
                            params![account.id, folder_id, gid],
                            |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, String>(3)?,
                                    r.get::<_, String>(4)?,
                                ))
                            },
                        )
                        .optional()
                    {
                        let sender = if !from_disp.trim().is_empty() {
                            from_disp
                        } else {
                            from_addr
                        };
                        new_inbox_arrivals.push(InboxArrival {
                            account_id: account.id.clone(),
                            folder_id: folder_id.to_owned(),
                            message_id: msg_id,
                            dedup_key: gid,
                            provider_received_ms: recv_ms,
                            from_display: sender,
                            subject: subj,
                            snippet: snip,
                        });
                    }
                }
            }

            let prev_history_id = sync_state.history_id.clone();
            match gmail_finish_page(
                true,
                committed_ok,
                total_to_fetch,
                &next_page_token,
                &prev_history_id,
                &page_history_id,
            ) {
                Some(PageCheckpoint::History {
                    page_token,
                    history_id,
                }) => {
                    let next_tok = page_token.to_owned();
                    sync_state.history_id = history_id.to_owned();
                    sync_state.page_token = next_tok.clone();
                    sync_state.initial_sync_done = true;
                    save_gmail_folder_sync_state(db, &account.id, folder_id, &sync_state, now_ts);
                    if next_tok.is_empty() {
                        break;
                    }
                    hist_page_token = next_tok;
                }
                _ => {
                    return Err(last_fetch_err.unwrap_or_else(|| {
                        SyncError::new(
                            "provider_unavailable",
                            "Gmail message fetch failed during history sync.",
                        )
                    }));
                }
            }
        }
        if !hist_expired {
            if account.auth_error.is_some() {
                set_auth_error(db, &account.id, None);
            }
            return Ok(FolderSyncOutcome {
                initial_sync_done: true,
                new_inbox_arrivals,
            });
        }
    }

    // 2. Bootstrap / paginated messages.list path.
    let started_from_empty_token = sync_state.page_token.is_empty();
    let mut profile_history_id = String::new();
    let mut all_bootstrap_gids: HashSet<String> = HashSet::new();
    let max_boot_pages = if background_single_batch {
        1
    } else {
        MAX_GMAIL_BOOTSTRAP_PAGES_PER_SYNC
    };
    for page_idx in 0..max_boot_pages {
        if sync_started.elapsed() >= sync_deadline {
            break;
        }
        let list_url = {
            let mut url = Url::parse(&format!("{base}/messages"))
                .map_err(|_| SyncError::sync("Invalid Gmail sync URL."))?;
            let mut qp = url.query_pairs_mut();
            if !is_all_mail {
                qp.append_pair("labelIds", &label_id);
            }
            qp.append_pair("maxResults", "25");
            if let Some(days) = horizon_days.filter(|&d| d > 0) {
                let cutoff_secs = (now_ts / 1000)
                    .saturating_sub(i64::from(days) * 86_400)
                    .max(0);
                qp.append_pair("q", &format!("after:{cutoff_secs}"));
            }
            if !sync_state.page_token.is_empty() {
                qp.append_pair("pageToken", &sync_state.page_token);
            }
            drop(qp);
            url.to_string()
        };

        let (_, list_opt) = fetch_gmail_json_with_auth_retry(
            host,
            db,
            account,
            &key,
            &mut blob,
            &overrides,
            &session,
            &mut refreshed_401,
            &list_url,
            "Gmail sync",
        )?;
        let list_json = list_opt.ok_or_else(|| SyncError::sync("Gmail message list missing."))?;
        let next_page_token = list_json["nextPageToken"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_owned();
        let list_history_id = parse_gmail_history_id(&list_json["historyId"]);
        // Capture getProfile watermark once on multi-page bootstrap before fetching Page 1 details
        // or subsequent older pages (skip single-page bootstraps to avoid an extra round-trip).
        if page_idx == 0
            && started_from_empty_token
            && sync_state.history_id.is_empty()
            && list_history_id.is_empty()
            && !next_page_token.is_empty()
        {
            let profile_url = format!("{base}/profile?fields=historyId");
            match fetch_gmail_json_with_auth_retry(
                host,
                db,
                account,
                &key,
                &mut blob,
                &overrides,
                &session,
                &mut refreshed_401,
                &profile_url,
                "Gmail profile watermark",
            ) {
                Ok((_, Some(prof_json))) => {
                    profile_history_id = parse_gmail_history_id(&prof_json["historyId"]);
                }
                Ok((_, None)) => {}
                Err(err) if err.code == "needs_auth" => return Err(err),
                Err(_) => {}
            }
        }
        let mut page_detail_history_id = String::new();
        let msgs = list_json["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        let mut gids_to_fetch = Vec::with_capacity(msgs.len());
        for item in msgs {
            if let Some(gid) = item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                gids_to_fetch.push(gid.to_owned());
            }
        }
        let total_listed = gids_to_fetch.len();
        let mut committed_ok = 0usize;
        let mut listed_gids = HashSet::with_capacity(total_listed);
        let mut details = Vec::with_capacity(total_listed);
        let mut deleted_gids = Vec::new();
        let mut last_fetch_err: Option<SyncError> = None;

        for gid in gids_to_fetch {
            match fetch_gmail_message_detail_with_retry(
                host,
                db,
                account,
                &key,
                &mut blob,
                &overrides,
                &session,
                &mut refreshed_401,
                &base,
                &gid,
                "full",
                Some(GMAIL_SYNC_DETAIL_FIELDS),
                MAX_HTTP_BODY_BYTES,
                is_loopback,
            ) {
                Ok(Some(detail)) => {
                    if sync_state.history_id.is_empty()
                        && profile_history_id.is_empty()
                        && list_history_id.is_empty()
                        && (started_from_empty_token || page_idx == 0)
                    {
                        let msg_hid = parse_gmail_history_id(&detail["historyId"]);
                        page_detail_history_id = max_history_id(&page_detail_history_id, &msg_hid);
                    }
                    listed_gids.insert(gid.clone());
                    details.push((gid, detail));
                    committed_ok += 1;
                }
                Ok(None) => {
                    deleted_gids.push(gid);
                    committed_ok += 1;
                }
                Err(err) => {
                    last_fetch_err = Some(err);
                }
            }
        }

        if started_from_empty_token {
            all_bootstrap_gids.extend(listed_gids.iter().cloned());
        }
        let complete_list =
            started_from_empty_token && next_page_token.is_empty() && committed_ok == total_listed;

        if next_page_token.is_empty() && !complete_list {
            probe_unreconciled_gmail_gids(
                host,
                db,
                account,
                folder_id,
                &key,
                &mut blob,
                &overrides,
                &session,
                &mut refreshed_401,
                &base,
                is_loopback,
                &mut listed_gids,
                &mut deleted_gids,
                &mut details,
            );
        }

        let reconcile_gids = if complete_list {
            &all_bootstrap_gids
        } else {
            &listed_gids
        };
        persist_gmail_details_batch(
            db,
            account,
            folder_id,
            &label_id,
            is_all_mail,
            complete_list,
            reconcile_gids,
            deleted_gids,
            details,
            &overrides,
        )?;

        // Lock the initial watermark once from getProfile or the first page that yields one;
        // subsequent pages of older messages must never raise history_id past concurrent changes.
        if sync_state.history_id.is_empty() {
            let anchor_hid = if !profile_history_id.is_empty() {
                profile_history_id.clone()
            } else if !list_history_id.is_empty() {
                list_history_id
            } else {
                page_detail_history_id
            };
            if !anchor_hid.is_empty() {
                sync_state.history_id = anchor_hid;
            }
        }

        match gmail_finish_page(
            false,
            committed_ok,
            total_listed,
            &next_page_token,
            &sync_state.history_id,
            &sync_state.history_id,
        ) {
            Some(PageCheckpoint::Bootstrap {
                page_token,
                complete,
            }) => {
                sync_state.page_token = page_token.to_owned();
                sync_state.initial_sync_done = complete;
                sync_state.horizon_days = horizon_days;
                sync_state.has_stored_horizon = true;
                save_gmail_folder_sync_state(db, &account.id, folder_id, &sync_state, now_ts);
                if complete {
                    break;
                }
            }
            _ => {
                sync_state.initial_sync_done = false;
                sync_state.horizon_days = horizon_days;
                sync_state.has_stored_horizon = true;
                save_gmail_folder_sync_state(db, &account.id, folder_id, &sync_state, now_ts);
                return Err(last_fetch_err.unwrap_or_else(|| {
                    SyncError::new(
                        "provider_unavailable",
                        "Gmail message fetch failed; retry sync.",
                    )
                }));
            }
        }
    }

    if account.auth_error.is_some() {
        set_auth_error(db, &account.id, None);
    }
    Ok(FolderSyncOutcome {
        initial_sync_done: sync_state.initial_sync_done,
        new_inbox_arrivals,
    })
}

const MAX_IMAP_SYNC_MESSAGES: usize = 100;
const MAX_IMAP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAP_BODY_SNIPPET_BYTES: usize = 16_384;
const MAX_IMAP_SNIPPET_CHARS: usize = 160;
const FOLDER_REVIEW_TTL_SECS: u64 = 120;

#[derive(Debug, Clone)]
struct ImapFolderReview {
    account_id: String,
    parent_path: String,
    expected_epoch: i64,
    created_at_secs: u64,
}

static IMAP_FOLDER_REVIEWS: LazyLock<
    Mutex<HashMap<(std::path::PathBuf, String), ImapFolderReview>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn has_imap_control_chars(value: &str) -> bool {
    value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn escape_imap_quoted(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn trim_folder_whitespace(input: &str) -> &str {
    input.trim_matches(|ch| {
        matches!(
            ch,
            '\u{0009}'..='\u{000d}'
                | ' '
                | '\u{00a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    })
}

fn validate_imap_folder_name(input: &str, delimiter: &str) -> Result<String, &'static str> {
    let name = trim_folder_whitespace(input);
    if name.is_empty()
        || name.encode_utf16().count() > 200
        || has_imap_control_chars(name)
        || delimiter.is_empty()
        || name.contains(delimiter)
        || name.contains(['*', '%'])
        || name.eq_ignore_ascii_case("INBOX")
    {
        return Err("unsupported");
    }
    Ok(name.to_owned())
}

fn check_folder_recovery_safe(profile_dir: Option<&std::path::Path>) -> Result<(), Value> {
    let Some(dir) = profile_dir else {
        return Err(fail(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ));
    };
    let recovery = dir.join("folder-recovery.sqlite");
    check_regular_file_metadata(&recovery, true, None)
        .map_err(|_| fail("folder_recovery", "Folder recovery storage path is unsafe."))?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = dir.join(format!("folder-recovery.sqlite{suffix}"));
        check_regular_file_metadata(&sidecar, true, None)
            .map_err(|_| fail("folder_recovery", "Folder recovery sidecar path is unsafe."))?;
    }
    Ok(())
}

fn imap_auth_command(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    overrides: &TestLoopbackEndpoints,
) -> Result<(String, Option<String>), SyncError> {
    if has_imap_control_chars(&account.username) {
        return Err(SyncError::new(
            "auth",
            "Credentials contain unsupported control characters.",
        ));
    }
    if account.auth_kind == "oauth2" {
        let cfg = load_google_client(host.profile_dir());
        let cid = cfg.as_ref().map(|c| c.client_id.as_str());
        let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
        let mut blob = blob_opt.ok_or_else(|| {
            set_auth_error(db, &account.id, Some(REAUTH_PROMPT));
            SyncError::new("needs_auth", "Mailbox OAuth credentials unavailable.")
        })?;
        blob = ensure_fresh_oauth_token(host, db, account, &key, &blob, overrides)
            .map_err(|err| SyncError::from_error_value(&err))?;
        if has_imap_control_chars(&blob.access_token) {
            return Err(SyncError::new(
                "auth",
                "Credentials contain unsupported control characters.",
            ));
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
            .ok_or_else(|| SyncError::new("auth", "Mailbox password unavailable."))?;
        if has_imap_control_chars(&pw) {
            return Err(SyncError::new(
                "auth",
                "Credentials contain unsupported control characters.",
            ));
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

fn force_imap_oauth_retry_with_db(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    failed_access_token: &str,
    overrides: &TestLoopbackEndpoints,
) -> Result<(), SyncError> {
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
    let Some(blob) = blob_opt else {
        set_auth_error(db, &account.id, Some(REAUTH_PROMPT));
        return Err(SyncError::new(
            "needs_auth",
            "Mailbox OAuth credentials unavailable.",
        ));
    };
    force_refresh_oauth_token_with_session(
        host,
        db,
        account,
        &key,
        &blob,
        failed_access_token,
        overrides,
        None,
    )
    .map(|_| ())
    .map_err(|err| SyncError::from_error_value(&err))
}

fn force_imap_oauth_retry(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    failed_access_token: Option<&str>,
) -> bool {
    let Ok(db) = open_mail_db(host.profile_dir()) else {
        return false;
    };
    let overrides = TestLoopbackEndpoints::from_env();
    let token = failed_access_token.unwrap_or("");
    if token.is_empty() {
        return false;
    }
    force_imap_oauth_retry_with_db(host, &db, account, token, &overrides).is_ok()
}

async fn authenticate_imap_session_with_caps<
    R: AsyncBufReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
>(
    reader: &mut R,
    wr: &mut W,
    auth_cmd: &str,
) -> Result<(String, Vec<String>), (&'static str, String)> {
    wr.write_all(auth_cmd.as_bytes())
        .await
        .map_err(|_| ("auth", "IMAP login failed.".to_owned()))?;
    wr.flush()
        .await
        .map_err(|_| ("auth", "IMAP login failed.".to_owned()))?;
    let mut continuations = 0usize;
    let mut untagged = Vec::new();
    for _ in 0..512 {
        let Some(line) = read_bounded_line_timeout(
            reader,
            Duration::from_secs(10),
            MAX_IMAP_PROTOCOL_LINE_BYTES,
            "IMAP authentication timed out.",
            "IMAP connection closed during authentication.",
            "IMAP authentication line exceeded size limit.",
        )
        .await
        .map_err(|msg| ("auth", msg))?
        else {
            return Err(("auth", "IMAP server closed the connection.".to_owned()));
        };
        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
        if let Some(ok) = parse_imap_tagged_status(&trimmed, "A001") {
            if ok {
                return Ok((trimmed, untagged));
            }
            return Err(("auth", "IMAP authentication rejected.".to_owned()));
        }
        if trimmed == "+" || trimmed.starts_with("+ ") {
            continuations += 1;
            if continuations > 4 {
                return Err(("auth", "IMAP authentication rejected.".to_owned()));
            }
            wr.write_all(b"\r\n")
                .await
                .map_err(|_| ("auth", "IMAP login failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("auth", "IMAP login failed.".to_owned()))?;
        } else {
            untagged.push(trimmed);
        }
    }
    Err((
        "auth",
        "IMAP authentication exceeded line limit.".to_owned(),
    ))
}

async fn authenticate_imap_session<R: AsyncBufReadExt + Unpin, W: AsyncWriteExt + Unpin>(
    reader: &mut R,
    wr: &mut W,
    auth_cmd: &str,
) -> Result<(), (&'static str, String)> {
    authenticate_imap_session_with_caps(reader, wr, auth_cmd)
        .await
        .map(|_| ())
}

async fn read_imap_tagged_bounded_timeout<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
    line_timeout: Duration,
) -> Result<(bool, String, Vec<String>), String> {
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    for _ in 0..2048 {
        let remaining = MAX_IMAP_RESPONSE_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err("IMAP response exceeded size limit.".to_owned());
        }
        let mut buf = Vec::new();
        if !read_bounded_line_bytes_timeout(
            reader,
            &mut buf,
            line_timeout,
            remaining,
            "IMAP server timed out.",
            "IMAP connection closed unexpectedly.",
            "IMAP response exceeded size limit.",
        )
        .await?
        {
            return Err("IMAP server closed the connection.".to_owned());
        }
        total_bytes = total_bytes.saturating_add(buf.len());
        let trimmed = String::from_utf8_lossy(&buf)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if let Some(ok) = parse_imap_tagged_status(&trimmed, tag) {
            return Ok((ok, trimmed, lines));
        }
        lines.push(trimmed);
    }
    Err("IMAP response exceeded line limit.".to_owned())
}

async fn read_imap_tagged_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
) -> Result<(bool, String, Vec<String>), String> {
    read_imap_tagged_bounded_timeout(reader, tag, Duration::from_secs(10)).await
}

fn extract_imap_uidvalidity(lines: &[String]) -> Option<i64> {
    for line in lines {
        let upper = line.to_ascii_uppercase();
        if let Some(idx) = upper.find("[UIDVALIDITY ") {
            let rest = &upper[idx + "[UIDVALIDITY ".len()..];
            if let Some(end) = rest.find(']') {
                if let Ok(val) = rest[..end].trim().parse::<i64>() {
                    if val > 0 {
                        return Some(val);
                    }
                }
            }
        }
    }
    None
}

fn parse_imap_select_exists(lines: &[String]) -> Option<i64> {
    lines
        .iter()
        .filter_map(|line| {
            let mut parts = line.split_ascii_whitespace();
            if parts.next()? != "*" {
                return None;
            }
            let count = parts.next()?.parse::<i64>().ok()?;
            let kw = parts.next()?;
            if !kw.eq_ignore_ascii_case("EXISTS") || parts.next().is_some() || count < 0 {
                return None;
            }
            Some(count)
        })
        .last()
}

fn parse_imap_search_uids(lines: &[String]) -> Vec<i64> {
    let mut out = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        let Some(after_star) = trimmed.strip_prefix('*') else {
            continue;
        };
        let after_star = after_star.trim_start();
        let Some(kw) = after_star.get(..6) else {
            continue;
        };
        if !kw.eq_ignore_ascii_case("SEARCH") {
            continue;
        }
        let rest = &after_star[6..];
        if !rest.is_empty() && !rest.as_bytes()[0].is_ascii_whitespace() {
            continue;
        }
        for tok in rest.split_whitespace() {
            if let Ok(uid) = tok.parse::<i64>() {
                if uid > 0 {
                    out.push(uid);
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[derive(Debug, Default)]
struct ImapFetchedRaw {
    uid: i64,
    flags: Vec<String>,
    internal_date_ms: Option<i64>,
    rfc822_size: usize,
    bodystructure: Option<String>,
    header_bytes: Vec<u8>,
    body_bytes: Vec<u8>,
    full_bytes: Vec<u8>,
    fetched_full: bool,
    sections: HashMap<String, Vec<u8>>,
}

#[derive(Clone)]
enum FetchLiteralKind {
    Header,
    Text,
    Full,
    Section(String),
    Other,
}

fn parse_fetch_uid(line: &str) -> Option<i64> {
    let upper = line.to_ascii_uppercase();
    let idx = upper.find("UID ")?;
    let rest = upper[idx + 4..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<i64>().ok().filter(|&v| v > 0)
}

fn parse_fetch_flags(line: &str) -> Option<Vec<String>> {
    let upper = line.to_ascii_uppercase();
    let idx = upper.find("FLAGS (")?;
    let rest = &line[idx + "FLAGS (".len()..];
    let end = rest.find(')')?;
    Some(rest[..end].split_whitespace().map(str::to_owned).collect())
}

fn parse_fetch_internaldate(line: &str) -> Option<i64> {
    let upper = line.to_ascii_uppercase();
    let idx = upper.find("INTERNALDATE \"")?;
    let rest = &line[idx + "INTERNALDATE \"".len()..];
    let end = rest.find('"')?;
    parse_rfc2822_or_imap_date_ms(&rest[..end])
}

fn parse_fetch_rfc822_size(line: &str) -> Option<usize> {
    let upper = line.to_ascii_uppercase();
    let idx = upper.find("RFC822.SIZE ")?;
    let rest = upper[idx + "RFC822.SIZE ".len()..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<usize>().ok()
}

struct BodyStructureAccum {
    buf: String,
    depth: usize,
    in_quote: bool,
    escape: bool,
}

impl BodyStructureAccum {
    fn new() -> Self {
        Self {
            buf: String::new(),
            depth: 0,
            in_quote: false,
            escape: false,
        }
    }

    fn scan_segment(&mut self, seg: &str) -> Option<usize> {
        for (i, b) in seg.bytes().enumerate() {
            if self.in_quote {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.in_quote = false;
                }
                continue;
            }
            match b {
                b'"' => self.in_quote = true,
                b'(' => self.depth += 1,
                b')' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

fn find_bodystructure_start(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let needle = b"BODYSTRUCTURE (";
    if bytes.len() < needle.len() {
        return None;
    }
    let mut in_quote = false;
    let mut escape = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quote {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quote = true;
            i += 1;
            continue;
        }
        let at_boundary = i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'(');
        if at_boundary
            && i + needle.len() <= bytes.len()
            && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn append_imap_quoted_literal(out: &mut String, raw: &[u8]) {
    out.push('"');
    for ch in String::from_utf8_lossy(raw).chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out.push('"');
}

fn extract_trailing_imap_literal(line: &str) -> Option<(usize, usize)> {
    let open = line.rfind('{')?;
    let after = &line[open + 1..];
    let close = after.find('}')?;
    if !after[close + 1..].trim().is_empty() {
        return None;
    }
    let digits = after[..close].trim_end_matches('+');
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let len = digits.parse::<usize>().ok()?;
    Some((open, len))
}

fn extract_trailing_body_section(upper_prefix: &str) -> Option<&str> {
    let candidate = if let Some(no_gt) = upper_prefix.strip_suffix('>') {
        let lt = no_gt.rfind('<')?;
        let origin = &no_gt[lt + 1..];
        if origin.is_empty() || !origin.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return None;
        }
        &no_gt[..lt]
    } else {
        upper_prefix
    };
    let inside_candidate = candidate.strip_suffix(']')?;
    let (before_kw, sec) = inside_candidate.rsplit_once("BODY[")?;
    if !before_kw.is_empty() && !matches!(before_kw.as_bytes().last(), Some(b' ' | b'\t' | b'(')) {
        return None;
    }
    if sec.contains(']') {
        return None;
    }
    Some(sec.trim())
}

#[allow(dead_code)]
fn parse_fetch_bodystructure(line: &str) -> Option<String> {
    let idx = find_bodystructure_start(line)?;
    let start = idx + "BODYSTRUCTURE ".len();
    let mut accum = BodyStructureAccum::new();
    let end = accum.scan_segment(&line[start..])?;
    Some(line[start..=start + end].to_owned())
}

fn parse_fetch_literal_header(line: &str) -> Option<(usize, FetchLiteralKind)> {
    let (open, len) = extract_trailing_imap_literal(line)?;
    let upper_prefix = line[..open].trim_end().to_ascii_uppercase();
    let kind = if let Some(sec) = extract_trailing_body_section(&upper_prefix) {
        if sec.is_empty() {
            FetchLiteralKind::Full
        } else if sec == "HEADER" || sec.starts_with("HEADER.") {
            FetchLiteralKind::Header
        } else if sec == "TEXT" {
            FetchLiteralKind::Text
        } else {
            FetchLiteralKind::Section(sec.to_owned())
        }
    } else {
        let last_tok = upper_prefix
            .rsplit(|c: char| c.is_ascii_whitespace() || c == '(')
            .next()
            .unwrap_or("");
        match last_tok {
            "RFC822" => FetchLiteralKind::Full,
            "RFC822.HEADER" => FetchLiteralKind::Header,
            "RFC822.TEXT" => FetchLiteralKind::Text,
            _ => FetchLiteralKind::Other,
        }
    };
    Some((len, kind))
}

fn parse_fetch_segment_attrs(msg: &mut ImapFetchedRaw, seg: &str) {
    if msg.uid == 0 {
        if let Some(uid) = parse_fetch_uid(seg) {
            msg.uid = uid;
        }
    }
    if msg.flags.is_empty() {
        if let Some(flags) = parse_fetch_flags(seg) {
            msg.flags = flags;
        }
    }
    if msg.internal_date_ms.is_none() {
        msg.internal_date_ms = parse_fetch_internaldate(seg);
    }
    if msg.rfc822_size == 0 {
        if let Some(sz) = parse_fetch_rfc822_size(seg) {
            msg.rfc822_size = sz;
        }
    }
}

async fn read_imap_literal_bytes<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    lit_len: usize,
    total_bytes: &mut usize,
    max_response_bytes: usize,
) -> Result<Vec<u8>, String> {
    if total_bytes.saturating_add(lit_len) > max_response_bytes {
        return Err("IMAP sync response exceeded size limit.".to_owned());
    }
    let mut raw = vec![0u8; lit_len];
    tokio::time::timeout(Duration::from_secs(15), reader.read_exact(&mut raw))
        .await
        .map_err(|_| "IMAP message download timed out.".to_owned())?
        .map_err(|_| "IMAP message download was truncated.".to_owned())?;
    *total_bytes = total_bytes.saturating_add(lit_len);
    Ok(raw)
}

async fn read_imap_fetch_items_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
    max_response_bytes: usize,
) -> Result<(bool, Vec<ImapFetchedRaw>), String> {
    let mut items = Vec::new();
    let mut current: Option<ImapFetchedRaw> = None;
    let mut bs_accum: Option<BodyStructureAccum> = None;
    let mut total_bytes = 0usize;

    for _ in 0..8192 {
        let remaining = max_response_bytes.saturating_sub(total_bytes);
        let line_cap = remaining.min(MAX_IMAP_FETCH_HEADER_LINE_BYTES);
        if line_cap == 0 {
            return Err("IMAP sync response exceeded size limit.".to_owned());
        }
        let mut line_buf = Vec::new();
        if !read_bounded_line_bytes_timeout(
            reader,
            &mut line_buf,
            Duration::from_secs(10),
            line_cap,
            "IMAP server timed out reading messages.",
            "IMAP connection dropped while reading messages.",
            "IMAP sync response exceeded size limit.",
        )
        .await?
        {
            return Err("IMAP server closed the connection during FETCH.".to_owned());
        }
        total_bytes = total_bytes.saturating_add(line_buf.len());
        let line = String::from_utf8_lossy(&line_buf);
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(ok) = parse_imap_tagged_status(trimmed, tag) {
            if let Some(prev) = current.take() {
                if prev.uid > 0 {
                    items.push(prev);
                }
            }
            return Ok((ok, items));
        }
        let upper = trimmed.to_ascii_uppercase();
        if trimmed.starts_with("* ") && upper.contains(" FETCH ") {
            if let Some(prev) = current.take() {
                if prev.uid > 0 {
                    items.push(prev);
                }
            }
            bs_accum = None;
            current = Some(ImapFetchedRaw::default());
        }
        if let Some(ref mut msg) = current {
            let mut active = trimmed;
            if let Some(mut accum) = bs_accum.take() {
                if let Some(end_idx) = accum.scan_segment(active) {
                    accum.buf.push_str(&active[..=end_idx]);
                    msg.bodystructure = Some(accum.buf);
                    active = &active[end_idx + 1..];
                } else {
                    if let Some((open_idx, lit_len)) = extract_trailing_imap_literal(active) {
                        let raw = read_imap_literal_bytes(
                            reader,
                            lit_len,
                            &mut total_bytes,
                            max_response_bytes,
                        )
                        .await?;
                        accum.buf.push_str(&active[..open_idx]);
                        append_imap_quoted_literal(&mut accum.buf, &raw);
                    } else {
                        accum.buf.push_str(active);
                        accum.buf.push(' ');
                    }
                    bs_accum = Some(accum);
                    continue;
                }
            }

            let literal_slice = if msg.bodystructure.is_none() {
                if let Some(kw_idx) = find_bodystructure_start(active) {
                    parse_fetch_segment_attrs(msg, &active[..kw_idx]);
                    let bs_start = kw_idx + "BODYSTRUCTURE ".len();
                    let bs_tail = &active[bs_start..];
                    let mut accum = BodyStructureAccum::new();
                    if let Some(end_rel) = accum.scan_segment(bs_tail) {
                        msg.bodystructure = Some(bs_tail[..=end_rel].to_owned());
                        let after_bs = &bs_tail[end_rel + 1..];
                        parse_fetch_segment_attrs(msg, after_bs);
                        after_bs
                    } else {
                        if let Some((open_rel, lit_len)) = extract_trailing_imap_literal(bs_tail) {
                            let raw = read_imap_literal_bytes(
                                reader,
                                lit_len,
                                &mut total_bytes,
                                max_response_bytes,
                            )
                            .await?;
                            accum.buf.push_str(&bs_tail[..open_rel]);
                            append_imap_quoted_literal(&mut accum.buf, &raw);
                        } else {
                            accum.buf.push_str(bs_tail);
                            accum.buf.push(' ');
                        }
                        bs_accum = Some(accum);
                        continue;
                    }
                } else {
                    parse_fetch_segment_attrs(msg, active);
                    active
                }
            } else {
                parse_fetch_segment_attrs(msg, active);
                active
            };

            if let Some((lit_len, kind)) = parse_fetch_literal_header(literal_slice) {
                let raw =
                    read_imap_literal_bytes(reader, lit_len, &mut total_bytes, max_response_bytes)
                        .await?;
                match kind {
                    FetchLiteralKind::Header => msg.header_bytes = raw,
                    FetchLiteralKind::Text => msg.body_bytes = raw,
                    FetchLiteralKind::Full => {
                        msg.full_bytes = raw;
                        msg.fetched_full = true;
                    }
                    FetchLiteralKind::Section(sec) => {
                        msg.sections.insert(sec, raw);
                    }
                    FetchLiteralKind::Other => {}
                }
            }
        }
    }
    Err("IMAP FETCH response exceeded line limit.".to_owned())
}

async fn read_imap_fetch_items<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
) -> Result<(bool, Vec<ImapFetchedRaw>), String> {
    read_imap_fetch_items_bounded(reader, tag, MAX_IMAP_RESPONSE_BYTES).await
}

fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn month_num(tok: &str) -> Option<i64> {
    match tok.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_tz_offset_secs(tok: &str) -> i64 {
    let trimmed = tok
        .trim()
        .trim_end_matches([',', ';'])
        .trim_start_matches('(')
        .trim_end_matches(')');
    let bytes = trimmed.as_bytes();
    if trimmed.is_ascii() && matches!(bytes.first(), Some(b'+' | b'-')) {
        let sign = if bytes[0] == b'-' { -1 } else { 1 };
        let hh_mm = if bytes.len() == 5 {
            trimmed.get(1..3).zip(trimmed.get(3..5))
        } else if bytes.len() == 6 && bytes.get(3) == Some(&b':') {
            trimmed.get(1..3).zip(trimmed.get(4..6))
        } else {
            None
        };
        if let Some((hh_s, mm_s)) = hh_mm {
            if hh_s.bytes().all(|b| b.is_ascii_digit()) && mm_s.bytes().all(|b| b.is_ascii_digit())
            {
                if let (Ok(hh), Ok(mm)) = (hh_s.parse::<i64>(), mm_s.parse::<i64>()) {
                    if hh <= 23 && mm <= 59 {
                        return sign * (hh * 3600 + mm * 60);
                    }
                }
            }
        }
    }
    match trimmed.to_ascii_uppercase().as_str() {
        "UTC" | "GMT" | "UT" | "Z" => 0,
        "EST" => -5 * 3600,
        "EDT" => -4 * 3600,
        "CST" => -6 * 3600,
        "CDT" => -5 * 3600,
        "MST" => -7 * 3600,
        "MDT" => -6 * 3600,
        "PST" => -8 * 3600,
        "PDT" => -7 * 3600,
        "CET" | "BST" => 3600,
        "CEST" | "EET" => 2 * 3600,
        "EEST" => 3 * 3600,
        "HKT" | "SGT" => 8 * 3600,
        "JST" | "KST" => 9 * 3600,
        _ => 0,
    }
}

fn parse_rfc2822_or_imap_date_ms(raw: &str) -> Option<i64> {
    let after_comma = raw.split_once(',').map_or(raw, |(_, rhs)| rhs).trim();
    // Preserve '-' in timezone offsets like -0500 while supporting IMAP "08-Dec-2026" date tokens.
    let mut parts_owned: Vec<String> = Vec::new();
    for (idx, tok) in after_comma.split_whitespace().enumerate() {
        if idx == 0 && tok.contains('-') {
            for sub in tok.split('-') {
                if !sub.is_empty() {
                    parts_owned.push(sub.to_owned());
                }
            }
        } else {
            parts_owned.push(tok.to_owned());
        }
    }
    if parts_owned.len() < 4 {
        return None;
    }
    let day = parts_owned[0].parse::<i64>().ok()?;
    let month = month_num(&parts_owned[1])?;
    let mut year = parts_owned[2].parse::<i64>().ok()?;
    if parts_owned[2].len() == 2 {
        year += if year >= 70 { 1900 } else { 2000 };
    }
    let hms_tok = parts_owned[3].trim_end_matches('Z');
    let hms: Vec<&str> = hms_tok.split(':').collect();
    if hms.len() < 2 {
        return None;
    }
    let hour = hms[0].parse::<i64>().ok()?;
    let min = hms[1].parse::<i64>().ok()?;
    let sec = hms.get(2).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    if !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let tz_secs = if parts_owned[3].ends_with('Z') {
        0
    } else {
        parts_owned
            .get(4)
            .map_or(0, |tok| parse_tz_offset_secs(tok))
    };
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec - tz_secs;
    Some(secs * 1000)
}

fn split_raw_rfc822(raw: &[u8]) -> (&[u8], &[u8]) {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        (&raw[..pos], &raw[pos + 4..])
    } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        (&raw[..pos], &raw[pos + 2..])
    } else {
        (raw, &[])
    }
}

fn parse_rfc5322_headers(raw_headers: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(raw_headers);
    let mut unfolded: Vec<String> = Vec::new();
    for line in text.lines() {
        let clean = line.trim_end_matches('\r');
        if clean.starts_with([' ', '\t']) {
            if let Some(last) = unfolded.last_mut() {
                last.push(' ');
                last.push_str(clean.trim_start());
            }
        } else if !clean.is_empty() {
            unfolded.push(clean.to_owned());
        }
    }
    unfolded
        .into_iter()
        .filter_map(|line| {
            let (name, val) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), val.trim().to_owned()))
        })
        .collect()
}

fn decode_quoted_printable(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len() {
                if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                        out.push(val);
                        i += 3;
                        continue;
                    }
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn decode_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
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

fn decode_charset_bytes(bytes: &[u8], charset: &str) -> String {
    let norm = charset
        .split('*')
        .next()
        .unwrap_or(charset)
        .trim()
        .to_ascii_lowercase();
    match norm.as_str() {
        "" | "utf-8" | "utf8" | "us-ascii" | "ascii" => String::from_utf8_lossy(bytes).into_owned(),
        "iso-8859-1" | "iso8859-1" | "iso_8859-1" | "latin1" | "latin-1" => decode_latin1(bytes),
        "windows-1252" | "cp1252" => decode_windows_1252(bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn decode_rfc2047_word(token: &str) -> Option<String> {
    let inner = token.strip_prefix("=?")?.strip_suffix("?=")?;
    let (charset_and_enc, encoded) = inner.rsplit_once('?')?;
    let (charset, enc) = charset_and_enc.split_once('?')?;
    let bytes = if enc.eq_ignore_ascii_case("B") {
        BASE64_STD.decode(encoded.as_bytes()).ok()?
    } else if enc.eq_ignore_ascii_case("Q") {
        let underscored: Vec<u8> = encoded
            .bytes()
            .map(|b| if b == b'_' { b' ' } else { b })
            .collect();
        decode_quoted_printable(&underscored)
    } else {
        return None;
    };
    Some(decode_charset_bytes(&bytes, charset))
}

fn decode_header_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut prev_encoded = false;
    while let Some(start) = rest.find("=?") {
        let prefix = &rest[..start];
        if !(prev_encoded && prefix.trim().is_empty()) {
            out.push_str(prefix);
        }
        let after_start = &rest[start + 2..];
        let Some(first_q) = after_start.find('?') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let after_first = &after_start[first_q + 1..];
        let Some(second_q) = after_first.find('?') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let after_second = &after_first[second_q + 1..];
        let Some(end) = after_second.find("?=") else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let total_end = start + 2 + first_q + 1 + second_q + 1 + end + 2;
        let word = &rest[start..total_end];
        if let Some(decoded) = decode_rfc2047_word(word) {
            out.push_str(&decoded);
            prev_encoded = true;
        } else {
            out.push_str(word);
            prev_encoded = false;
        }
        rest = &rest[total_end..];
    }
    out.push_str(rest);
    out.trim().to_owned()
}

fn extract_display_name(from_addr: &str) -> String {
    let trimmed = from_addr.trim();
    if let Some((head, _)) = trimmed.rsplit_once('<') {
        let name = head.trim().trim_matches('"').trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    String::new()
}

fn extract_header_param(header_val: &str, key: &str) -> Option<String> {
    let needle = format!("{}=", key.to_ascii_lowercase());
    for part in header_val.split(';') {
        let trimmed = part.trim();
        if trimmed.to_ascii_lowercase().starts_with(&needle) {
            let val = trimmed[needle.len()..].trim().trim_matches('"');
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn decode_body_bytes(bytes: &[u8], cte: &str, charset: &str) -> String {
    let decoded = if cte.eq_ignore_ascii_case("base64") {
        let compact: Vec<u8> = bytes
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        BASE64_STD
            .decode(&compact)
            .unwrap_or_else(|_| bytes.to_vec())
    } else if cte.eq_ignore_ascii_case("quoted-printable") {
        decode_quoted_printable(bytes)
    } else {
        bytes.to_vec()
    };
    decode_charset_bytes(&decoded, charset)
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

#[derive(Debug, Clone)]
enum BsVal {
    List(Vec<BsVal>),
    Atom(String),
    Nil,
}

impl BsVal {
    fn as_str(&self) -> Option<&str> {
        match self {
            BsVal::Atom(s) => Some(s.as_str()),
            _ => None,
        }
    }
    fn as_list(&self) -> Option<&[BsVal]> {
        match self {
            BsVal::List(v) => Some(v.as_slice()),
            _ => None,
        }
    }
}

fn parse_bs_node(bytes: &[u8], pos: &mut usize, depth: usize) -> Option<BsVal> {
    if depth > 24 {
        return None;
    }
    while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
    if *pos >= bytes.len() {
        return None;
    }
    match bytes[*pos] {
        b'(' => {
            *pos += 1;
            let mut items = Vec::new();
            while *pos < bytes.len() {
                while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
                    *pos += 1;
                }
                if *pos >= bytes.len() {
                    break;
                }
                if bytes[*pos] == b')' {
                    *pos += 1;
                    return Some(BsVal::List(items));
                }
                let item = parse_bs_node(bytes, pos, depth + 1)?;
                items.push(item);
            }
            Some(BsVal::List(items))
        }
        b'"' => {
            *pos += 1;
            let mut buf = Vec::new();
            while *pos < bytes.len() {
                let b = bytes[*pos];
                *pos += 1;
                if b == b'\\' && *pos < bytes.len() {
                    buf.push(bytes[*pos]);
                    *pos += 1;
                } else if b == b'"' {
                    break;
                } else {
                    buf.push(b);
                }
            }
            Some(BsVal::Atom(String::from_utf8_lossy(&buf).into_owned()))
        }
        _ => {
            let start = *pos;
            while *pos < bytes.len()
                && !bytes[*pos].is_ascii_whitespace()
                && bytes[*pos] != b'('
                && bytes[*pos] != b')'
            {
                *pos += 1;
            }
            let tok = String::from_utf8_lossy(&bytes[start..*pos]).into_owned();
            if tok.eq_ignore_ascii_case("NIL") {
                Some(BsVal::Nil)
            } else {
                Some(BsVal::Atom(tok))
            }
        }
    }
}

fn bs_kv_lookup(val: &BsVal, key: &str) -> Option<String> {
    let list = val.as_list()?;
    let mut i = 0;
    while i + 1 < list.len() {
        if list[i]
            .as_str()
            .is_some_and(|k| k.eq_ignore_ascii_case(key))
        {
            return list[i + 1].as_str().map(str::to_owned);
        }
        i += 2;
    }
    None
}

fn collect_bodystructure_attachments(
    node: &BsVal,
    section: &str,
    depth: usize,
    out: &mut Vec<Value>,
    explicit_attachment_ids: &mut HashSet<String>,
) {
    if depth > 16 {
        return;
    }
    let Some(items) = node.as_list() else {
        return;
    };
    if items.is_empty() {
        return;
    }
    if matches!(items.first(), Some(BsVal::List(_))) {
        let mut part_idx = 0usize;
        for item in items {
            if matches!(item, BsVal::List(_)) {
                part_idx += 1;
                let child_sec = if section.is_empty() {
                    part_idx.to_string()
                } else {
                    format!("{section}.{part_idx}")
                };
                collect_bodystructure_attachments(
                    item,
                    &child_sec,
                    depth + 1,
                    out,
                    explicit_attachment_ids,
                );
            } else {
                break;
            }
        }
        return;
    }

    let type_str = items
        .first()
        .and_then(BsVal::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let subtype_str = items
        .get(1)
        .and_then(BsVal::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime_type = if type_str.is_empty() {
        "application/octet-stream".to_owned()
    } else if subtype_str.is_empty() {
        type_str.clone()
    } else {
        format!("{type_str}/{subtype_str}")
    };
    let param_name = items
        .get(2)
        .and_then(|v| bs_kv_lookup(v, "name"))
        .map(|s| decode_header_value(&s))
        .unwrap_or_default();
    let content_id = items
        .get(3)
        .and_then(BsVal::as_str)
        .map(|s| s.trim().trim_matches(['<', '>']).to_owned())
        .filter(|s| !s.is_empty());
    let encoding = items
        .get(5)
        .and_then(BsVal::as_str)
        .unwrap_or("")
        .to_owned();
    let size = items
        .get(6)
        .and_then(BsVal::as_str)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);

    let mut disp_type = String::new();
    let mut disp_filename = String::new();
    for item in items.iter().skip(7) {
        if let Some(disp_list) = item.as_list() {
            if let Some(first_str) = disp_list.first().and_then(BsVal::as_str) {
                let lower = first_str.to_ascii_lowercase();
                if lower == "attachment" || lower == "inline" {
                    disp_type = lower;
                    if let Some(params_val) = disp_list.get(1) {
                        if let Some(fname) = bs_kv_lookup(params_val, "filename") {
                            disp_filename = decode_header_value(&fname);
                        }
                    }
                    break;
                }
            }
        }
    }

    let filename = if !disp_filename.is_empty() {
        disp_filename
    } else {
        param_name
    };
    let is_attachment = disp_type == "attachment"
        || (!filename.is_empty() && (disp_type != "inline" || type_str != "text"));
    if is_attachment {
        let part_id = if section.is_empty() {
            "1".to_owned()
        } else {
            section.to_owned()
        };
        let mut att = json!({
            "id": part_id,
            "partId": part_id,
            "filename": if filename.is_empty() { "attachment" } else { &filename },
            "mimeType": mime_type,
            "size": size,
            "encoding": encoding,
            "disposition": if disp_type.is_empty() { "attachment" } else { &disp_type },
        });
        if disp_type == "attachment" {
            explicit_attachment_ids.insert(part_id);
        }
        if let Some(cid) = content_id {
            att["contentId"] = json!(cid);
        }
        out.push(att);
    }
}

fn extract_bodystructure_attachments_with_explicit(bs_raw: &str) -> (Vec<Value>, HashSet<String>) {
    let mut pos = 0usize;
    let Some(root) = parse_bs_node(bs_raw.as_bytes(), &mut pos, 0) else {
        return (Vec::new(), HashSet::new());
    };
    let mut out = Vec::new();
    let mut explicit = HashSet::new();
    collect_bodystructure_attachments(&root, "", 0, &mut out, &mut explicit);
    (out, explicit)
}

#[allow(dead_code)]
fn extract_bodystructure_attachments(bs_raw: &str) -> Vec<Value> {
    extract_bodystructure_attachments_with_explicit(bs_raw).0
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[derive(Default)]
struct ExtractedMimeParts {
    text_body: String,
    html_body: Option<String>,
    attachments: Vec<Value>,
    inline_cid: InlineCidCollector,
    replaced_cid_keys: HashSet<String>,
    skipped_cid_keys: HashSet<String>,
    explicit_attachment_part_ids: HashSet<String>,
    decoded_attachments: Vec<DecodedAttachmentBytes>,
    unclosed_multipart: bool,
}

struct MimeDelimiter {
    start: usize,
    is_closing: bool,
    body_start: usize,
}

/// Finds RFC 2046 §5.1.1 MIME multipart delimiter lines (`--boundary` at line start
/// followed by optional LWSP and CRLF/LF, or `--` + optional LWSP + CRLF/LF/EOF).
fn find_imap_mime_delimiters(raw_body: &[u8], boundary: &str) -> Vec<MimeDelimiter> {
    if boundary.is_empty() {
        return Vec::new();
    }
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();
    let mut delims = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = find_bytes(&raw_body[search_from..], marker_bytes) {
        let abs = search_from + rel;
        if abs != 0 && raw_body[abs - 1] != b'\n' {
            search_from = abs + 1;
            continue;
        }
        let after_marker = abs + marker_bytes.len();
        let (is_closing, tail_start) =
            if raw_body.get(after_marker..after_marker + 2) == Some(b"--") {
                (true, after_marker + 2)
            } else {
                (false, after_marker)
            };
        let mut lwsp_end = tail_start;
        while let Some(&b) = raw_body.get(lwsp_end) {
            if b == b' ' || b == b'\t' {
                lwsp_end += 1;
            } else {
                break;
            }
        }
        let body_start = if raw_body[lwsp_end..].starts_with(b"\r\n") {
            lwsp_end + 2
        } else if raw_body[lwsp_end..].starts_with(b"\n") {
            lwsp_end + 1
        } else if is_closing && lwsp_end == raw_body.len() {
            lwsp_end
        } else {
            search_from = abs + 1;
            continue;
        };
        delims.push(MimeDelimiter {
            start: abs,
            is_closing,
            body_start,
        });
        if is_closing {
            break;
        }
        search_from = body_start;
    }
    delims
}

fn extract_imap_mime_recursive(
    headers: &[(String, String)],
    raw_body: &[u8],
    section_prefix: &str,
    depth: usize,
    collect_inline_cid: bool,
    out: &mut ExtractedMimeParts,
) {
    if depth > 16 || raw_body.is_empty() {
        return;
    }
    let header_get = |name: &str| -> &str {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v.as_str())
    };
    let ct = header_get("content-type");
    let cte = header_get("content-transfer-encoding");
    let cd = header_get("content-disposition");
    let cid = header_get("content-id");
    let ct_lower = ct.to_ascii_lowercase();
    let mime_base = ct_lower.split(';').next().unwrap_or("").trim().to_owned();

    if mime_base.starts_with("multipart/") {
        if let Some(boundary) = extract_header_param(ct, "boundary") {
            let delims = find_imap_mime_delimiters(raw_body, &boundary);
            if delims.is_empty() {
                out.unclosed_multipart = true;
                return;
            }
            let mut saw_closing = false;
            for (i, delim) in delims.iter().enumerate() {
                if delim.is_closing {
                    saw_closing = true;
                    break;
                }
                let part_end = delims.get(i + 1).map_or(raw_body.len(), |next| next.start);
                let mut slice = &raw_body[delim.body_start..part_end];
                if let Some(stripped) = slice.strip_suffix(b"\r\n") {
                    slice = stripped;
                } else if let Some(stripped) = slice.strip_suffix(b"\n") {
                    slice = stripped;
                }
                let (p_hdr_bytes, p_body_bytes) = split_raw_rfc822(slice);
                let p_headers = parse_rfc5322_headers(p_hdr_bytes);
                let child_sec = if section_prefix.is_empty() {
                    (i + 1).to_string()
                } else {
                    format!("{section_prefix}.{}", i + 1)
                };
                extract_imap_mime_recursive(
                    &p_headers,
                    p_body_bytes,
                    &child_sec,
                    depth + 1,
                    collect_inline_cid,
                    out,
                );
            }
            if !saw_closing {
                out.unclosed_multipart = true;
            }
            return;
        }
    }

    let disp_type = cd
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let filename = extract_header_param(cd, "filename")
        .or_else(|| extract_header_param(ct, "name"))
        .map(|s| decode_header_value(&s))
        .unwrap_or_default();
    let cid_clean = cid.trim().trim_matches(['<', '>']);
    if collect_inline_cid && !cid_clean.is_empty() {
        let mut inserted = false;
        if let Some(norm_mime) = normalize_inline_raster_mime(&mime_base) {
            if let Some(img_bytes) = decode_mime_part_raw_bytes(raw_body, cte) {
                inserted = out
                    .inline_cid
                    .try_insert_bytes(cid_clean, norm_mime, &img_bytes);
            }
        }
        if !inserted {
            out.skipped_cid_keys.insert(cid_clean.to_ascii_lowercase());
        }
    }

    let is_attachment = disp_type == "attachment"
        || (!filename.is_empty() && (disp_type != "inline" || !mime_base.starts_with("text/")));

    if is_attachment {
        let part_id = if section_prefix.is_empty() {
            "1".to_owned()
        } else {
            section_prefix.to_owned()
        };
        let eff_filename = if filename.is_empty() {
            "attachment".to_owned()
        } else {
            filename
        };
        let eff_mime = if mime_base.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            mime_base.clone()
        };
        if disp_type == "attachment" {
            out.explicit_attachment_part_ids.insert(part_id.clone());
        }
        if !out.unclosed_multipart {
            if let Some(decoded) =
                decode_mime_part_raw_bytes_bounded(raw_body, cte, MAX_ATTACHMENT_BYTES_CACHE)
            {
                if decoded.len() <= MAX_ATTACHMENT_BYTES_CACHE {
                    out.decoded_attachments.push(DecodedAttachmentBytes {
                        attachment_id: part_id.clone(),
                        filename: eff_filename.clone(),
                        mime: eff_mime.clone(),
                        data: decoded,
                    });
                }
            }
        }
        let mut att = json!({
            "id": part_id,
            "partId": part_id,
            "filename": eff_filename,
            "mimeType": eff_mime,
            "size": raw_body.len(),
            "disposition": if disp_type.is_empty() { "attachment" } else { &disp_type },
        });
        if !cid_clean.is_empty() {
            att["contentId"] = json!(cid_clean);
        }
        out.attachments.push(att);
        return;
    }

    let charset = extract_header_param(ct, "charset").unwrap_or_default();
    let decoded = decode_body_bytes(raw_body, cte, &charset);
    if mime_base == "text/html" {
        if out.html_body.is_none() && !decoded.trim().is_empty() {
            out.html_body = Some(decoded);
        }
    } else if (mime_base.is_empty() || mime_base == "text/plain")
        && out.text_body.is_empty()
        && !decoded.trim().is_empty()
    {
        out.text_body = decoded;
    }
}

fn extract_imap_mime_parts_with_cid(
    headers: &[(String, String)],
    raw_body: &[u8],
    body_cap: usize,
    collect_inline_cid: bool,
) -> ExtractedMimeParts {
    let mut out = ExtractedMimeParts::default();
    extract_imap_mime_recursive(headers, raw_body, "", 0, collect_inline_cid, &mut out);
    if out.text_body.is_empty() {
        if let Some(ref html) = out.html_body {
            out.text_body = strip_html_tags(html);
        }
    }
    if body_cap > 0 {
        out.text_body = out.text_body.chars().take(body_cap).collect();
        if let Some(ref html) = out.html_body {
            if html.chars().count() > body_cap {
                out.html_body = Some(html.chars().take(body_cap).collect());
            }
        }
    }
    if collect_inline_cid && !out.inline_cid.images.is_empty() {
        if let Some(ref html) = out.html_body {
            let (replaced_html, replaced_cids) =
                replace_cid_images_in_html_tracking(html, &out.inline_cid.images);
            out.html_body = Some(replaced_html);
            out.replaced_cid_keys = replaced_cids;
        }
    }
    if !out.replaced_cid_keys.is_empty() {
        let replaced = &out.replaced_cid_keys;
        let explicit = &out.explicit_attachment_part_ids;
        let mut keep_ids = HashSet::new();
        out.attachments.retain(|att| {
            let part_id = att["id"].as_str().unwrap_or("");
            let is_inlined_cid = !explicit.contains(part_id)
                && att["contentId"]
                    .as_str()
                    .is_some_and(|cid| replaced.contains(&cid.trim().to_ascii_lowercase()));
            if !is_inlined_cid {
                keep_ids.insert(part_id.to_owned());
            }
            !is_inlined_cid
        });
        out.decoded_attachments
            .retain(|item| keep_ids.contains(&item.attachment_id));
    }
    out
}

fn make_snippet(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_IMAP_SNIPPET_CHARS)
        .collect()
}

fn split_recipients(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(ch);
            }
            ',' if !in_quotes => {
                let item = decode_header_value(cur.trim());
                if !item.is_empty() {
                    out.push(item);
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let tail = decode_header_value(cur.trim());
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

struct OwnedImapRow {
    id: String,
    uid: i64,
    uid_validity: i64,
    thread_id: String,
    rfc_id: Option<String>,
    in_reply_to: Option<String>,
    subject: String,
    snippet: String,
    from_addr: String,
    bare_from: String,
    from_display_name: String,
    to_json: String,
    cc_json: String,
    recipient_headers_json: String,
    date_iso: String,
    list_sort_ts: i64,
    unread: bool,
    starred: bool,
    is_draft: bool,
    text_body: String,
    html_body: Option<String>,
    has_attachments: bool,
    attachments_json: String,
    body_complete: bool,
    list_unsubscribe_json: Option<String>,
    decoded_attachments: Vec<DecodedAttachmentBytes>,
}

fn convert_imap_fetched_row(
    account_id: &str,
    folder_id: &str,
    uid_validity: i64,
    now_fallback_ms: i64,
    raw: ImapFetchedRaw,
) -> OwnedImapRow {
    let fetched_full = raw.fetched_full;
    let rfc822_size = raw.rfc822_size;
    let (hdr_bytes, body_bytes): (&[u8], &[u8]) = if !raw.header_bytes.is_empty() {
        (&raw.header_bytes, &raw.body_bytes)
    } else {
        split_raw_rfc822(&raw.full_bytes)
    };
    let headers = parse_rfc5322_headers(hdr_bytes);
    let header_get = |name: &str| -> &str {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v.as_str())
    };
    let header_pairs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let subject = decode_header_value(header_get("subject"));
    let from_addr = decode_header_value(header_get("from"));
    let bare_from = bare_address(&from_addr);
    let from_display_name = extract_display_name(&from_addr);
    let to_list = split_recipients(header_get("to"));
    let to_json = serde_json::to_string(&to_list).unwrap_or_else(|_| "[]".into());
    let cc_json = extract_cc_json(header_pairs.iter().copied());
    let recipient_headers_json = build_recipient_headers_json(header_pairs.iter().copied());
    let rfc_raw = header_get("message-id").trim();
    let rfc_id = (!rfc_raw.is_empty()).then(|| rfc_raw.to_owned());
    let refs_first = header_get("references")
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty());
    let in_reply = header_get("in-reply-to").trim();
    let in_reply_to = (!in_reply.is_empty()).then(|| in_reply.to_owned());
    let thread_id = refs_first
        .or(in_reply_to.as_deref())
        .or(rfc_id.as_deref())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{account_id}:imap:{folder_id}:{}", raw.uid));
    let ts = parse_rfc2822_or_imap_date_ms(header_get("date"))
        .or(raw.internal_date_ms)
        .unwrap_or(now_fallback_ms);
    let date_iso = now_iso_utc(ts);
    let unread = !raw.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen"));
    let starred = raw
        .flags
        .iter()
        .any(|f| f.eq_ignore_ascii_case("\\Flagged"));
    let is_draft = raw.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Draft"));

    let (mut bs_attachments, explicit_bs_ids) = raw
        .bodystructure
        .as_deref()
        .map(extract_bodystructure_attachments_with_explicit)
        .unwrap_or_default();
    let mime_cap = if fetched_full {
        MAX_ON_DEMAND_BODY_BYTES
    } else {
        MAX_IMAP_BODY_SNIPPET_BYTES
    };
    let mut mime = extract_imap_mime_parts_with_cid(&headers, body_bytes, mime_cap, true);
    if !bs_attachments.is_empty() && !mime.replaced_cid_keys.is_empty() {
        bs_attachments.retain(|att| {
            let part_id = att["id"].as_str().unwrap_or("");
            let is_inlined_cid = !explicit_bs_ids.contains(part_id)
                && att["contentId"].as_str().is_some_and(|cid| {
                    mime.replaced_cid_keys
                        .contains(&cid.trim().to_ascii_lowercase())
                });
            !is_inlined_cid
        });
    }
    let attachments = if !bs_attachments.is_empty() {
        bs_attachments
    } else {
        mime.attachments
    };
    let has_attachments = !attachments.is_empty();
    let attachments_json = serde_json::to_string(&attachments).unwrap_or_else(|_| "[]".to_owned());

    let unresolved_cid = mime
        .html_body
        .as_deref()
        .is_some_and(|h| html_has_unresolved_cid(h, &mime.skipped_cid_keys));
    let body_truncated = !fetched_full
        && (body_bytes.len() >= MAX_IMAP_BODY_SNIPPET_BYTES
            || mime.unclosed_multipart
            || (rfc822_size > 0
                && rfc822_size
                    > hdr_bytes
                        .len()
                        .saturating_add(body_bytes.len())
                        .saturating_add(32))
            || (has_attachments && mime.html_body.is_none() && mime.text_body.is_empty())
            || unresolved_cid);
    let body_complete = !body_truncated;

    let decoded_attachments = if !body_truncated {
        let kept_ids: HashSet<&str> = attachments
            .iter()
            .filter_map(|a| a["id"].as_str())
            .collect();
        mime.decoded_attachments
            .retain(|item| kept_ids.contains(item.attachment_id.as_str()));
        mime.decoded_attachments
    } else {
        Vec::new()
    };
    let allow_loopback_unsub = TestLoopbackEndpoints::from_env().dkim_verify_port.is_some();
    let list_unsubscribe_json =
        (!hdr_bytes.is_empty() && hdr_bytes.len() <= MAX_UNSUB_HEADER_BYTES).then(|| {
            extract_list_unsubscribe_json_from_pairs(
                header_pairs.iter().copied(),
                allow_loopback_unsub,
            )
        });

    let snippet = make_snippet(&mime.text_body);
    let id = if folder_id == "INBOX" {
        format!("{account_id}:imap:{uid_validity}:{}", raw.uid)
    } else {
        format!("{account_id}:imap:{folder_id}:{uid_validity}:{}", raw.uid)
    };

    OwnedImapRow {
        id,
        uid: raw.uid,
        uid_validity,
        thread_id,
        rfc_id,
        in_reply_to,
        subject,
        snippet,
        from_addr,
        bare_from,
        from_display_name,
        to_json,
        cc_json,
        recipient_headers_json,
        date_iso,
        list_sort_ts: ts,
        unread,
        starred,
        is_draft,
        text_body: mime.text_body,
        html_body: mime.html_body,
        has_attachments,
        attachments_json,
        body_complete,
        list_unsubscribe_json,
        decoded_attachments,
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn reconcile_imap_folder_sync(
    db: &mut rusqlite::Connection,
    account_id: &str,
    folder_id: &str,
    exists_count: i64,
    eff_uv: i64,
    prev_uv: i64,
    search_ok: bool,
    all_server_uids: &HashSet<i64>,
    rows: &[OwnedImapRow],
    synced_at_ms: i64,
) -> Result<(), String> {
    reconcile_imap_folder_sync_detailed(
        db,
        account_id,
        folder_id,
        exists_count,
        eff_uv,
        prev_uv,
        search_ok,
        all_server_uids,
        rows,
        &[],
        &[],
        false,
        None,
        synced_at_ms,
    )
}

#[allow(clippy::too_many_arguments)]
fn reconcile_imap_folder_sync_detailed(
    db: &mut rusqlite::Connection,
    account_id: &str,
    folder_id: &str,
    exists_count: i64,
    eff_uv: i64,
    prev_uv: i64,
    search_all_ok: bool,
    all_server_uids: &HashSet<i64>,
    rows: &[OwnedImapRow],
    flag_updates: &[(i64, bool, bool)],
    deleted_window_uids: &[i64],
    window_reconciled: bool,
    initial_sync_done_opt: Option<bool>,
    synced_at_ms: i64,
) -> Result<(), String> {
    if exists_count < 0 {
        return Err("Invalid IMAP EXISTS count.".to_owned());
    }
    ensure_messages_sync_columns(db);
    crate::storage::ensure_mail_actions_reconciled_column(db);
    let tx = db
        .transaction()
        .map_err(|_| "Could not start IMAP sync transaction.".to_owned())?;
    let guards = crate::storage::load_pending_action_guards(&tx, account_id, folder_id);
    let action_candidates = load_unreconciled_imap_candidates(&tx, account_id);
    let folder_is_drafts = table_exists(&tx, "folders")
        && tx
            .query_row(
                "SELECT well_known FROM folders WHERE account_id = ?1 AND path = ?2 LIMIT 1",
                params![account_id, folder_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
            .is_some_and(|w| w.trim().eq_ignore_ascii_case("drafts"));

    if table_exists(&tx, "messages") {
        let mcols = table_columns(&tx, "messages");
        let has_pending = mcols.contains("draft_pending");
        let has_is_draft = mcols.contains("is_draft");
        let has_starred = mcols.contains("starred");
        let has_html = mcols.contains("html_body");
        let has_has_att = mcols.contains("has_attachments");
        let has_att_json = mcols.contains("attachments_json");
        let has_body_complete = mcols.contains("body_complete");
        let has_has_body = mcols.contains("has_body");
        let has_cc = mcols.contains("cc_json");
        let has_in_reply_to = mcols.contains("in_reply_to");
        let has_rh = mcols.contains("recipient_headers_json");
        let has_list_unsub = mcols.contains("list_unsubscribe_json");
        // All UID-based reconciliation queries filter on `uid > 0` (or matched `row.uid`),
        // so server drafts (`is_draft = 1, draft_pending = 0`) sync cleanly while local
        // unsent/edited drafts (`draft_pending = 1` or `uid = 0`) remain untouched.
        let not_pending = if has_pending {
            "COALESCE(draft_pending, 0) = 0"
        } else if has_is_draft {
            "COALESCE(is_draft, 0) = 0"
        } else {
            "1 = 1"
        };

        if prev_uv > 0 && eff_uv > 0 && prev_uv != eff_uv {
            let sql = format!(
                "SELECT id FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending} AND uid > 0"
            );
            crate::storage::delete_matching_ids_unless_protected(
                &tx,
                &sql,
                params![account_id, folder_id],
                &guards.protected_move_ids,
            );
        } else if exists_count == 0 {
            let sql = format!(
                "SELECT id FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending} AND uid > 0"
            );
            crate::storage::delete_matching_ids_unless_protected(
                &tx,
                &sql,
                params![account_id, folder_id],
                &guards.protected_move_ids,
            );
        } else if search_all_ok {
            let scan_sql = format!(
                "SELECT id, uid FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending} AND uid > 0"
            );
            let stale_ids: Vec<String> = {
                let mut stmt = tx
                    .prepare(&scan_sql)
                    .map_err(|_| "Could not inspect cached messages.".to_owned())?;
                let collected: Vec<String> = stmt
                    .query_map(params![account_id, folder_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    })
                    .map_err(|_| "Could not inspect cached messages.".to_owned())?
                    .filter_map(Result::ok)
                    .filter(|(id, uid)| {
                        !all_server_uids.contains(uid) && !guards.protected_move_ids.contains(id)
                    })
                    .map(|(id, _)| id)
                    .collect();
                collected
            };
            for id in stale_ids {
                let _ = tx.execute("DELETE FROM messages WHERE id = ?1", [id]);
            }
        } else if window_reconciled && !deleted_window_uids.is_empty() {
            for del_uid in deleted_window_uids {
                let sel_sql = format!(
                    "SELECT id FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4 AND {not_pending}"
                );
                crate::storage::delete_matching_ids_unless_protected(
                    &tx,
                    &sel_sql,
                    params![account_id, folder_id, del_uid, eff_uv],
                    &guards.protected_move_ids,
                );
            }
        }

        // Apply lightweight FLAGS updates ONLY when local unread/starred actually differs!
        for &(uid, remote_unread, remote_starred) in flag_updates {
            if guards.is_suppressed_imap_source(uid, eff_uv) {
                continue;
            }
            let starred_expr = if has_starred {
                "COALESCE(starred, 0)"
            } else {
                "0"
            };
            let existing: Option<(String, i64, i64)> = tx
                .query_row(
                    &format!(
                        "SELECT id, COALESCE(unread, 0), {starred_expr} FROM messages
                         WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4 AND {not_pending}
                         ORDER BY rowid ASC LIMIT 1"
                    ),
                    params![account_id, folder_id, uid, eff_uv],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .ok()
                .flatten();
            if let Some((kept_id, local_unread_i, local_starred_i)) = existing {
                let keep_unread = guards.protected_read_ids.contains(&kept_id);
                let eff_unread = if keep_unread {
                    local_unread_i != 0
                } else {
                    remote_unread
                };
                let keep_starred = guards.protected_star_ids.contains(&kept_id);
                let eff_starred = if keep_starred {
                    local_starred_i != 0
                } else {
                    remote_starred
                };
                let unread_changed = eff_unread != (local_unread_i != 0);
                let starred_changed = has_starred && eff_starred != (local_starred_i != 0);
                if unread_changed || starred_changed {
                    if has_starred {
                        tx.execute(
                            "UPDATE messages SET unread = ?1, starred = ?2 WHERE id = ?3",
                            params![i64::from(eff_unread), i64::from(eff_starred), kept_id],
                        )
                        .map_err(|_| "Could not update IMAP message flags.".to_owned())?;
                    } else {
                        tx.execute(
                            "UPDATE messages SET unread = ?1 WHERE id = ?2",
                            params![i64::from(eff_unread), kept_id],
                        )
                        .map_err(|_| "Could not update IMAP message flags.".to_owned())?;
                    }
                }
            }
        }

        let extended = mcols.contains("gmail_id") && has_body_complete;
        for row in rows {
            if guards.is_suppressed_imap_source(row.uid, row.uid_validity) {
                continue;
            }
            let eff_is_draft = row.is_draft || folder_is_drafts;
            let eff_rh = if row.recipient_headers_json.trim().is_empty() {
                "{\"replyTo\":[]}"
            } else {
                row.recipient_headers_json.as_str()
            };
            let eff_cc = if row.cc_json.trim().is_empty() {
                "[]"
            } else {
                row.cc_json.as_str()
            };
            let starred_expr = if has_starred {
                "COALESCE(starred, 0)"
            } else {
                "0"
            };
            let complete_expr = if has_body_complete {
                "COALESCE(body_complete, 0)"
            } else {
                "1"
            };
            let att_expr = if has_has_att {
                "COALESCE(has_attachments, 0)"
            } else {
                "0"
            };
            let pending_expr = if has_pending {
                "COALESCE(draft_pending, 0)"
            } else {
                "0"
            };
            let draft_expr = if has_is_draft {
                "COALESCE(is_draft, 0)"
            } else {
                "0"
            };
            let rh_missing_expr = if has_rh {
                "CASE WHEN recipient_headers_json IS NULL THEN 1 ELSE 0 END"
            } else {
                "0"
            };
            let unsub_missing_expr = if has_list_unsub {
                "CASE WHEN list_unsubscribe_json IS NULL THEN 1 ELSE 0 END"
            } else {
                "0"
            };
            struct ExistingImapSyncRow {
                kept_id: String,
                local_unread_i: i64,
                local_starred_i: i64,
                local_complete_i: i64,
                local_att_i: i64,
                local_subj: String,
                local_text: String,
                local_pending_i: i64,
                local_draft_i: i64,
                local_rh_missing_i: i64,
                local_unsub_missing_i: i64,
            }
            let existing: Option<ExistingImapSyncRow> = tx
                .query_row(
                    &format!(
                        "SELECT id, COALESCE(unread, 0), {starred_expr}, {complete_expr}, {att_expr},
                                COALESCE(subject, ''), COALESCE(text_body, ''),
                                {pending_expr}, {draft_expr}, {rh_missing_expr}, {unsub_missing_expr}
                         FROM messages
                         WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4
                         ORDER BY rowid ASC LIMIT 1"
                    ),
                    params![account_id, folder_id, row.uid, row.uid_validity],
                    |r| {
                        Ok(ExistingImapSyncRow {
                            kept_id: r.get(0)?,
                            local_unread_i: r.get(1)?,
                            local_starred_i: r.get(2)?,
                            local_complete_i: r.get(3)?,
                            local_att_i: r.get(4)?,
                            local_subj: r.get(5)?,
                            local_text: r.get(6)?,
                            local_pending_i: r.get(7)?,
                            local_draft_i: r.get(8)?,
                            local_rh_missing_i: r.get(9)?,
                            local_unsub_missing_i: r.get(10)?,
                        })
                    },
                )
                .optional()
                .ok()
                .flatten();

            if let Some(ExistingImapSyncRow {
                kept_id,
                local_unread_i,
                local_starred_i,
                local_complete_i,
                local_att_i,
                local_subj,
                local_text,
                local_pending_i,
                local_draft_i,
                local_rh_missing_i,
                local_unsub_missing_i,
            }) = existing
            {
                if local_pending_i != 0 {
                    continue;
                }
                let keep_unread = guards.protected_read_ids.contains(&kept_id);
                let eff_unread = if keep_unread {
                    local_unread_i != 0
                } else {
                    row.unread
                };
                let keep_starred = guards.protected_star_ids.contains(&kept_id);
                let eff_starred = if keep_starred {
                    local_starred_i != 0
                } else {
                    row.starred
                };
                let unread_changed = eff_unread != (local_unread_i != 0);
                let starred_changed = has_starred && eff_starred != (local_starred_i != 0);
                let body_improves = (local_complete_i == 0 && row.body_complete)
                    || (local_text.is_empty() && !row.text_body.is_empty());
                let att_changed = has_has_att && row.has_attachments && local_att_i == 0;
                let subj_changed = local_subj != row.subject;
                let headers_missing = local_rh_missing_i != 0;
                let unsub_missing = has_list_unsub
                    && local_unsub_missing_i != 0
                    && row.list_unsubscribe_json.is_some();
                let draft_changed = has_is_draft && (local_draft_i != i64::from(eff_is_draft));
                if !unread_changed
                    && !starred_changed
                    && !body_improves
                    && !att_changed
                    && !subj_changed
                    && !headers_missing
                    && !unsub_missing
                    && !draft_changed
                {
                    continue;
                }

                let mut sets = vec![
                    "thread_id = ?1".to_owned(),
                    "rfc_message_id = COALESCE(?2, rfc_message_id)".to_owned(),
                    "subject = ?3".to_owned(),
                    "snippet = CASE WHEN ?4 != '' THEN ?4 ELSE snippet END".to_owned(),
                    "from_addr = ?5".to_owned(),
                    "to_json = ?6".to_owned(),
                    "date_iso = ?7".to_owned(),
                    "list_sort_ts = ?8".to_owned(),
                    "unread = ?9".to_owned(),
                    "text_body = CASE WHEN ?10 != 0 AND COALESCE(text_body, '') != '' THEN text_body ELSE COALESCE(NULLIF(?11, ''), text_body) END".to_owned(),
                ];
                let mut vals: Vec<rusqlite::types::Value> = vec![
                    row.thread_id.clone().into(),
                    row.rfc_id.clone().into(),
                    row.subject.clone().into(),
                    row.snippet.clone().into(),
                    row.from_addr.clone().into(),
                    row.to_json.clone().into(),
                    row.date_iso.clone().into(),
                    row.list_sort_ts.into(),
                    i64::from(eff_unread).into(),
                    i64::from(local_complete_i != 0).into(),
                    row.text_body.clone().into(),
                ];
                if mcols.contains("from_address") {
                    vals.push(row.bare_from.clone().into());
                    sets.push(format!("from_address = ?{}", vals.len()));
                }
                if mcols.contains("from_display_name") {
                    vals.push(row.from_display_name.clone().into());
                    sets.push(format!("from_display_name = ?{}", vals.len()));
                }
                if has_cc {
                    vals.push(eff_cc.to_owned().into());
                    sets.push(format!("cc_json = ?{}", vals.len()));
                }
                if has_in_reply_to {
                    vals.push(row.in_reply_to.clone().into());
                    let p = vals.len();
                    sets.push(format!("in_reply_to = COALESCE(?{p}, in_reply_to)"));
                }
                if has_rh {
                    vals.push(eff_rh.to_owned().into());
                    sets.push(format!("recipient_headers_json = ?{}", vals.len()));
                }
                if has_is_draft {
                    vals.push(i64::from(eff_is_draft).into());
                    sets.push(format!("is_draft = ?{}", vals.len()));
                }
                if has_starred {
                    vals.push(i64::from(eff_starred).into());
                    sets.push(format!("starred = ?{}", vals.len()));
                }
                if has_html {
                    vals.push(row.html_body.clone().into());
                    let p = vals.len();
                    sets.push(format!(
                        "html_body = CASE WHEN ?10 != 0 AND COALESCE(html_body, '') != '' THEN html_body ELSE COALESCE(?{p}, html_body) END"
                    ));
                }
                if has_body_complete {
                    vals.push(i64::from(row.body_complete).into());
                    let p = vals.len();
                    sets.push(format!(
                        "body_complete = CASE WHEN COALESCE(body_complete, 0) = 1 THEN 1 ELSE ?{p} END"
                    ));
                }
                if has_has_att {
                    vals.push(i64::from(row.has_attachments).into());
                    let p = vals.len();
                    sets.push(format!(
                        "has_attachments = CASE WHEN ?{p} != 0 THEN 1 ELSE COALESCE(has_attachments, 0) END"
                    ));
                }
                if has_att_json {
                    vals.push(row.attachments_json.clone().into());
                    let p = vals.len();
                    sets.push(format!(
                        "attachments_json = CASE WHEN ?{p} != '[]' AND ?{p} != '' THEN ?{p} ELSE COALESCE(attachments_json, '[]') END"
                    ));
                }
                if has_list_unsub {
                    if let Some(ref lu) = row.list_unsubscribe_json {
                        vals.push(lu.clone().into());
                        let p = vals.len();
                        sets.push(format!(
                            "list_unsubscribe_json = COALESCE(list_unsubscribe_json, ?{p})"
                        ));
                    }
                }
                let kept_id_for_att = kept_id.clone();
                vals.push(kept_id.into());
                let id_p = vals.len();
                let update_sql =
                    format!("UPDATE messages SET {} WHERE id = ?{id_p}", sets.join(", "));
                tx.execute(&update_sql, rusqlite::params_from_iter(vals))
                    .map_err(|_| "Could not update synced IMAP message.".to_owned())?;
                if !row.decoded_attachments.is_empty() {
                    upsert_attachment_bytes_batch(
                        &tx,
                        account_id,
                        &kept_id_for_att,
                        &row.decoded_attachments,
                    );
                }
            } else {
                let mut chosen_id = row.id.clone();
                let mut suffix = 1usize;
                while tx
                    .query_row(
                        "SELECT 1 FROM messages WHERE id = ?1 LIMIT 1",
                        [&chosen_id],
                        |_| Ok(1),
                    )
                    .optional()
                    .unwrap_or(None)
                    .is_some()
                {
                    chosen_id = format!("{}:{suffix}", row.id);
                    suffix += 1;
                }
                let mut cols = vec![
                    "id",
                    "account_id",
                    "folder_path",
                    "uid",
                    "uid_validity",
                    "thread_id",
                    "rfc_message_id",
                    "subject",
                    "snippet",
                    "from_addr",
                    "to_json",
                    "date_iso",
                    "list_sort_ts",
                    "unread",
                    "text_body",
                ];
                let mut vals: Vec<rusqlite::types::Value> = vec![
                    chosen_id.into(),
                    account_id.to_owned().into(),
                    folder_id.to_owned().into(),
                    row.uid.into(),
                    row.uid_validity.into(),
                    row.thread_id.clone().into(),
                    row.rfc_id.clone().into(),
                    row.subject.clone().into(),
                    row.snippet.clone().into(),
                    row.from_addr.clone().into(),
                    row.to_json.clone().into(),
                    row.date_iso.clone().into(),
                    row.list_sort_ts.into(),
                    i64::from(row.unread).into(),
                    row.text_body.clone().into(),
                ];
                if extended || mcols.contains("from_address") {
                    cols.push("from_address");
                    vals.push(row.bare_from.clone().into());
                }
                if extended || mcols.contains("from_display_name") {
                    cols.push("from_display_name");
                    vals.push(row.from_display_name.clone().into());
                }
                if has_cc {
                    cols.push("cc_json");
                    vals.push(eff_cc.to_owned().into());
                }
                if has_in_reply_to {
                    cols.push("in_reply_to");
                    vals.push(row.in_reply_to.clone().into());
                }
                if has_rh {
                    cols.push("recipient_headers_json");
                    vals.push(eff_rh.to_owned().into());
                }
                if has_is_draft {
                    cols.push("is_draft");
                    vals.push(i64::from(eff_is_draft).into());
                }
                if has_starred {
                    cols.push("starred");
                    vals.push(i64::from(row.starred).into());
                }
                if has_html {
                    cols.push("html_body");
                    vals.push(row.html_body.clone().into());
                }
                if has_has_att {
                    cols.push("has_attachments");
                    vals.push(i64::from(row.has_attachments).into());
                }
                if has_att_json {
                    cols.push("attachments_json");
                    vals.push(row.attachments_json.clone().into());
                }
                if has_body_complete {
                    cols.push("body_complete");
                    vals.push(i64::from(row.body_complete).into());
                }
                if has_has_body {
                    let has_body = i64::from(
                        !row.text_body.is_empty()
                            || row.html_body.as_ref().is_some_and(|h| !h.is_empty()),
                    );
                    cols.push("has_body");
                    vals.push(has_body.into());
                }
                if mcols.contains("gmail_id") {
                    cols.push("gmail_id");
                    vals.push(rusqlite::types::Value::Null);
                }
                let chosen_id_for_att = cols
                    .first()
                    .and_then(|_| vals.first())
                    .and_then(|v| match v {
                        rusqlite::types::Value::Text(s) => Some(s.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let mut conflict_updates = vec![
                    "account_id = excluded.account_id",
                    "folder_path = excluded.folder_path",
                    "uid = excluded.uid",
                    "uid_validity = excluded.uid_validity",
                    "thread_id = excluded.thread_id",
                    "rfc_message_id = COALESCE(excluded.rfc_message_id, messages.rfc_message_id)",
                    "subject = excluded.subject",
                    "snippet = CASE WHEN excluded.snippet != '' THEN excluded.snippet ELSE messages.snippet END",
                    "from_addr = excluded.from_addr",
                    "to_json = excluded.to_json",
                    "date_iso = excluded.date_iso",
                    "list_sort_ts = excluded.list_sort_ts",
                    "unread = excluded.unread",
                ];
                if has_list_unsub {
                    if let Some(ref lu) = row.list_unsubscribe_json {
                        cols.push("list_unsubscribe_json");
                        vals.push(lu.clone().into());
                        conflict_updates.push(
                            "list_unsubscribe_json = COALESCE(messages.list_unsubscribe_json, excluded.list_unsubscribe_json)",
                        );
                    }
                }
                let placeholders: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
                if has_cc {
                    conflict_updates.push("cc_json = excluded.cc_json");
                }
                if has_in_reply_to {
                    conflict_updates
                        .push("in_reply_to = COALESCE(excluded.in_reply_to, messages.in_reply_to)");
                }
                if has_rh {
                    conflict_updates.push(
                        "recipient_headers_json = COALESCE(NULLIF(excluded.recipient_headers_json, ''), messages.recipient_headers_json)",
                    );
                }
                if has_is_draft {
                    conflict_updates.push("is_draft = excluded.is_draft");
                }
                let pending_guard = if has_pending {
                    " WHERE COALESCE(messages.draft_pending, 0) = 0"
                } else {
                    ""
                };
                let insert_sql = format!(
                    "INSERT INTO messages ({}) VALUES ({}) ON CONFLICT(id) DO UPDATE SET {}{}",
                    cols.join(", "),
                    placeholders.join(", "),
                    conflict_updates.join(", "),
                    pending_guard,
                );
                tx.execute(&insert_sql, rusqlite::params_from_iter(vals))
                    .map_err(|_| "Could not persist synced IMAP message.".to_owned())?;
                if !row.decoded_attachments.is_empty() && !chosen_id_for_att.is_empty() {
                    upsert_attachment_bytes_batch(
                        &tx,
                        account_id,
                        &chosen_id_for_att,
                        &row.decoded_attachments,
                    );
                }
            }
        }

        if table_exists(&tx, "folders") {
            let fcols = table_columns(&tx, "folders");
            let count_not_pending = if folder_is_drafts {
                if has_pending {
                    "COALESCE(draft_pending, 0) = 0"
                } else {
                    "1 = 1"
                }
            } else {
                match (has_pending, has_is_draft) {
                    (true, true) => "COALESCE(draft_pending, 0) = 0 AND COALESCE(is_draft, 0) = 0",
                    (true, false) => "COALESCE(draft_pending, 0) = 0",
                    (false, true) => "COALESCE(is_draft, 0) = 0",
                    (false, false) => "1 = 1",
                }
            };
            let count_sql = format!(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN unread != 0 THEN 1 ELSE 0 END), 0)
                 FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {count_not_pending}"
            );
            let (db_total, db_unread) = tx
                .query_row(&count_sql, params![account_id, folder_id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })
                .unwrap_or((0, 0));
            let complete_sync = if let Some(done) = initial_sync_done_opt {
                done
            } else {
                !search_all_ok || all_server_uids.len() <= MAX_IMAP_SYNC_MESSAGES
            };
            let final_total = if exists_count == 0 {
                0
            } else if search_all_ok && complete_sync {
                db_total
            } else {
                exists_count.max(db_total)
            };

            let mut sets = Vec::new();
            if fcols.contains("total") {
                sets.push(format!("total = {final_total}"));
            }
            if fcols.contains("unread") {
                sets.push(format!("unread = {db_unread}"));
            }
            if fcols.contains("uid_validity") && eff_uv > 0 {
                sets.push(format!("uid_validity = {eff_uv}"));
            }
            if fcols.contains("synced_at") {
                sets.push(format!("synced_at = {synced_at_ms}"));
            }
            if fcols.contains("initial_sync_done") {
                sets.push(format!("initial_sync_done = {}", i64::from(complete_sync)));
            }
            if fcols.contains("uid_cursor") {
                let max_uid = if search_all_ok {
                    all_server_uids
                        .iter()
                        .copied()
                        .max()
                        .unwrap_or(0)
                        .max(rows.iter().map(|r| r.uid).max().unwrap_or(0))
                        .max(flag_updates.iter().map(|(u, _, _)| *u).max().unwrap_or(0))
                } else {
                    rows.iter()
                        .map(|r| r.uid)
                        .max()
                        .unwrap_or(0)
                        .max(flag_updates.iter().map(|(u, _, _)| *u).max().unwrap_or(0))
                };
                let uv_changed = prev_uv > 0 && eff_uv > 0 && prev_uv != eff_uv;
                if uv_changed {
                    sets.push(format!("uid_cursor = {max_uid}"));
                } else if max_uid > 0 {
                    sets.push(format!(
                        "uid_cursor = MAX(COALESCE(uid_cursor, 0), {max_uid})"
                    ));
                }
            }
            if !sets.is_empty() {
                let update_sql = format!(
                    "UPDATE folders SET {} WHERE account_id = ?1 AND path = ?2",
                    sets.join(", ")
                );
                let _ = tx.execute(&update_sql, params![account_id, folder_id]);
            }
            if prev_uv > 0 && eff_uv > 0 && prev_uv != eff_uv && table_exists(&tx, "inbox_rules") {
                let is_inbox = folder_id.eq_ignore_ascii_case("INBOX")
                    || tx
                        .query_row(
                            "SELECT well_known FROM folders WHERE account_id = ?1 AND path = ?2 LIMIT 1",
                            params![account_id, folder_id],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .optional()
                        .ok()
                        .flatten()
                        .flatten()
                        .is_some_and(|w| w.trim().eq_ignore_ascii_case("inbox"));
                if is_inbox {
                    let rcols = table_columns(&tx, "inbox_rules");
                    if rcols.contains("uid_validity") {
                        let _ = tx.execute(
                            "UPDATE inbox_rules SET since_uid = 0, uid_validity = ?1 WHERE account_id = ?2",
                            params![eff_uv, account_id],
                        );
                    } else {
                        let _ = tx.execute(
                            "UPDATE inbox_rules SET since_uid = 0 WHERE account_id = ?1",
                            params![account_id],
                        );
                    }
                }
            }
        }
    }

    if !action_candidates.is_empty() && table_columns(&tx, "mail_actions").contains("reconciled_at")
    {
        let reconciled_ts = synced_at_ms.max(1);
        for cand in action_candidates {
            if cand.src_folder != folder_id {
                continue;
            }
            let uv_changed = (prev_uv > 0 && eff_uv > 0 && prev_uv != eff_uv)
                || (cand.src_uv > 0 && eff_uv > 0 && cand.src_uv != eff_uv);
            let folder_empty = exists_count == 0;
            let full_list_confirmed = search_all_ok;
            let warm_uid_confirmed = window_reconciled
                && cand.src_uid > 0
                && (flag_updates.iter().any(|&(u, _, _)| u == cand.src_uid)
                    || deleted_window_uids.contains(&cand.src_uid)
                    || rows.iter().any(|r| r.uid == cand.src_uid));
            if uv_changed || folder_empty || full_list_confirmed || warm_uid_confirmed {
                let _ = tx.execute(
                    "UPDATE mail_actions SET reconciled_at = ?1 WHERE id = ?2 AND phase = 'closed'",
                    params![reconciled_ts, cand.action_id],
                );
            }
        }
    }

    tx.commit()
        .map_err(|_| "Could not commit IMAP sync transaction.".to_owned())?;
    Ok(())
}

const IMAP_FETCH_CHUNK_SIZE: usize = 20;

fn imap_search_rejection_message(lines: &[String], err_line: &str) -> String {
    let joined = lines.join(" ");
    let evidence = ErrorEvidence {
        gmail_diagnostic: None,
        status: None,
        code: "sync",
        server_response_code: "",
        response_code: "",
        response_status: if err_line.to_ascii_uppercase().contains(" BAD ") {
            "BAD"
        } else {
            "NO"
        },
        message: err_line,
        response_text: &joined,
        response: err_line,
        authentication_failed: false,
    };
    let code = search_error_code(&evidence);
    format!("IMAP UID SEARCH failed ({code}).")
}

fn sync_imap_folder(
    host: &mut dyn SpokeHost,
    db: &mut rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
    payload: &Value,
    rule_planner: Option<ImapRulePlanner>,
) -> Result<FolderSyncOutcome, SyncError> {
    if folder_id.trim().is_empty() || has_imap_control_chars(folder_id) {
        return Err(SyncError::sync("Invalid IMAP folder path."));
    }
    ensure_folder_sync_columns(db);
    ensure_messages_sync_columns(db);
    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let folder_meta = folders_for(db, &account.id)
        .into_iter()
        .find(|f| f.path == folder_id);
    let folder_is_drafts = folder_meta
        .as_ref()
        .and_then(|f| f.well_known.as_deref())
        .is_some_and(|w| w.trim().eq_ignore_ascii_case("drafts"));
    let prev_uv = folder_meta.as_ref().map_or(0, |f| f.uid_validity);
    let prev_cursor = folder_meta.as_ref().map_or(0, |f| f.uid_cursor);
    let prev_synced_at = folder_meta.as_ref().and_then(|f| f.synced_at);
    let prev_initial_done = folder_meta.as_ref().is_none_or(|f| f.initial_sync_done);

    let mut cached_window_uids: Vec<i64> = if table_exists(db, "messages") && prev_cursor > 0 {
        let mcols = table_columns(db, "messages");
        let not_pending = if mcols.contains("draft_pending") {
            "COALESCE(draft_pending, 0) = 0"
        } else if mcols.contains("is_draft") {
            "COALESCE(is_draft, 0) = 0"
        } else {
            "1 = 1"
        };
        let mut stmt = db
            .prepare(&format!(
                "SELECT uid FROM messages
                 WHERE account_id = ?1 AND folder_path = ?2 AND uid > 0 AND uid_validity = ?3 AND {not_pending}
                 ORDER BY uid DESC LIMIT {MAX_IMAP_SYNC_MESSAGES}"
            ))
            .ok();
        stmt.as_mut()
            .and_then(|s| {
                s.query_map(params![account.id, folder_id, prev_uv], |r| {
                    r.get::<_, i64>(0)
                })
                .ok()
                .map(|it| it.filter_map(Result::ok).collect())
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if prev_cursor > 0 {
        for cand in load_unreconciled_imap_candidates(db, &account.id) {
            if cand.src_folder == folder_id
                && cand.src_uid > 0
                && (cand.src_uv <= 0 || prev_uv <= 0 || cand.src_uv == prev_uv)
                && !cached_window_uids.contains(&cand.src_uid)
            {
                cached_window_uids.push(cand.src_uid);
            }
        }
    }
    let min_cached_uid: i64 = if table_exists(db, "messages") && prev_uv > 0 {
        db.query_row(
            "SELECT MIN(uid) FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND uid > 0 AND uid_validity = ?3",
            params![account.id, folder_id, prev_uv],
            |r| r.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
        .unwrap_or(0)
    } else {
        0
    };

    let now_check = effective_now_ms(&overrides);
    let should_refresh_folders =
        folder_id.eq_ignore_ascii_case("INBOX") || imap_folder_list_stale(&account.id, now_check);
    let list_timeout = if is_loopback {
        Duration::from_millis(150)
    } else {
        Duration::from_secs(10)
    };
    let mut retry = ImapLoginRetry::default();

    loop {
        let (auth_cmd, used_oauth_token) = imap_auth_command(host, db, account, &overrides)?;
        let can_renew = used_oauth_token.is_some();
        let rt = tokio_rt().map_err(|_| SyncError::sync("Runtime error."))?;
        enum ImapSyncAttemptError {
            Auth(String),
            SelectRejected(String, Option<(String, Vec<FolderSpec>)>),
            Other(String),
        }
        let sync_started = Instant::now();
        let sync_deadline =
            effective_sync_deadline_for_payload(&overrides, is_loopback, Some(payload));
        let res = rt.block_on(async {
            let (mut reader, mut wr, _caps) = connect_imap_stream(
                &account.imap_host,
                port,
                account.imap_port,
                account.imap_tls,
                is_loopback,
            )
            .await
            .map_err(ImapSyncAttemptError::Other)?;
            authenticate_imap_session(&mut reader, &mut wr, &auth_cmd)
                .await
                .map_err(|(_, msg)| ImapSyncAttemptError::Auth(msg))?;

            let select_cmd = format!(
                "A002 SELECT \"{}\"\r\n",
                escape_imap_quoted(folder_id)
            );
            wr.write_all(select_cmd.as_bytes())
                .await
                .map_err(|_| ImapSyncAttemptError::Other("IMAP SELECT failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ImapSyncAttemptError::Other("IMAP SELECT failed.".to_owned()))?;
            let (select_ok, _, select_lines) = read_imap_tagged_bounded(&mut reader, "A002")
                .await
                .map_err(ImapSyncAttemptError::Other)?;
            if !select_ok {
                let mut reconciled_list = None;
                if wr.write_all(b"A003 LIST \"\" \"*\"\r\n").await.is_ok()
                    && wr.flush().await.is_ok()
                {
                    if let Ok((true, _, list_lines)) =
                        read_imap_tagged_bounded_timeout(&mut reader, "A003", list_timeout).await
                    {
                        let (delim, parsed) = build_folder_specs_from_list(&list_lines);
                        if !parsed.is_empty() {
                            reconciled_list = Some((delim, parsed));
                        }
                    }
                }
                let _ = wr.write_all(b"A004 LOGOUT\r\n").await;
                let _ = wr.flush().await;
                return Err(ImapSyncAttemptError::SelectRejected(
                    "IMAP SELECT rejected the folder.".to_owned(),
                    reconciled_list,
                ));
            }

            let Some(exists_count) = parse_imap_select_exists(&select_lines) else {
                let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
                let _ = wr.flush().await;
                return Err(ImapSyncAttemptError::Other(
                    "IMAP SELECT response omitted EXISTS count.".to_owned(),
                ));
            };
            let server_uv = extract_imap_uidvalidity(&select_lines).unwrap_or(0);
            let uv_changed = prev_uv > 0 && server_uv > 0 && prev_uv != server_uv;
            let is_warm_incremental = !uv_changed
                && prev_cursor > 0
                && prev_synced_at.is_some_and(|t| t > 0)
                && exists_count > 0;

            let mut search_all_ok = false;
            let mut all_uids = Vec::new();
            let mut new_warm_uids: HashSet<i64> = HashSet::new();
            let mut fetched = Vec::new();
            let mut flag_updates: Vec<(i64, bool, bool)> = Vec::new();
            let mut deleted_window_uids: Vec<i64> = Vec::new();
            let mut window_reconciled = false;
            let mut initial_sync_done = true;
            let mut next_tag_num: usize = 3;

            if exists_count > 0 {
                let mut fetch_chunks: Vec<Vec<i64>> = Vec::new();
                let mut has_older_backfill = false;
                if is_warm_incremental {
                    let range = u32::try_from(prev_cursor)
                        .ok()
                        .and_then(uid_after)
                        .unwrap_or_else(|| format!("{}:*", prev_cursor.saturating_add(1)));
                    let tag = format!("A{next_tag_num:03}");
                    next_tag_num += 1;
                    let search_cmd = format!("{tag} UID SEARCH UID {range}\r\n");
                    wr.write_all(search_cmd.as_bytes())
                        .await
                        .map_err(|_| ImapSyncAttemptError::Other("IMAP UID SEARCH failed.".to_owned()))?;
                    wr.flush()
                        .await
                        .map_err(|_| ImapSyncAttemptError::Other("IMAP UID SEARCH failed.".to_owned()))?;
                    let (s_ok, s_line, search_lines) =
                        read_imap_tagged_bounded(&mut reader, &tag)
                            .await
                            .map_err(ImapSyncAttemptError::Other)?;
                    if !s_ok {
                        return Err(ImapSyncAttemptError::Other(imap_search_rejection_message(
                            &search_lines,
                            &s_line,
                        )));
                    }
                    let mut new_uids: Vec<i64> = parse_imap_search_uids(&search_lines)
                        .into_iter()
                        .filter(|&u| u > prev_cursor)
                        .collect();
                    new_uids.sort_unstable();
                    new_uids.dedup();
                    new_warm_uids.extend(new_uids.iter().copied());
                    // Warm new UIDs MUST be fetched in ascending order so a deadline
                    // cut-off advances uid_cursor monotonically with zero skipped UIDs.
                    for chunk in new_uids.chunks(IMAP_FETCH_CHUNK_SIZE) {
                        fetch_chunks.push(chunk.to_vec());
                    }

                    if !prev_initial_done && min_cached_uid > 1 {
                        let back_tag = format!("A{next_tag_num:03}");
                        next_tag_num += 1;
                        let back_cmd =
                            format!("{back_tag} UID SEARCH UID 1:{}\r\n", min_cached_uid - 1);
                        wr.write_all(back_cmd.as_bytes())
                            .await
                            .map_err(|_| ImapSyncAttemptError::Other("IMAP UID SEARCH failed.".to_owned()))?;
                        wr.flush()
                            .await
                            .map_err(|_| ImapSyncAttemptError::Other("IMAP UID SEARCH failed.".to_owned()))?;
                        let (b_ok, b_line, back_lines) =
                            read_imap_tagged_bounded(&mut reader, &back_tag)
                                .await
                                .map_err(ImapSyncAttemptError::Other)?;
                        if !b_ok {
                            return Err(ImapSyncAttemptError::Other(imap_search_rejection_message(
                                &back_lines,
                                &b_line,
                            )));
                        }
                        let mut older: Vec<i64> = parse_imap_search_uids(&back_lines)
                            .into_iter()
                            .filter(|&u| u < min_cached_uid)
                            .collect();
                        older.sort_unstable();
                        older.dedup();
                        let take_start = older.len().saturating_sub(MAX_IMAP_SYNC_MESSAGES);
                        initial_sync_done = take_start == 0;
                        has_older_backfill = !older[take_start..].is_empty();
                        let mut older_chunks: Vec<Vec<i64>> = older[take_start..]
                            .chunks(IMAP_FETCH_CHUNK_SIZE)
                            .map(|c| c.to_vec())
                            .collect();
                        older_chunks.reverse();
                        fetch_chunks.extend(older_chunks);
                    } else {
                        initial_sync_done = prev_initial_done;
                    }
                } else {
                    let tag = format!("A{next_tag_num:03}");
                    next_tag_num += 1;
                    wr.write_all(format!("{tag} UID SEARCH ALL\r\n").as_bytes())
                        .await
                        .map_err(|_| ImapSyncAttemptError::Other("IMAP UID SEARCH failed.".to_owned()))?;
                    wr.flush()
                        .await
                        .map_err(|_| ImapSyncAttemptError::Other("IMAP UID SEARCH failed.".to_owned()))?;
                    let (s_ok, s_line, search_lines) =
                        read_imap_tagged_bounded(&mut reader, &tag)
                            .await
                            .map_err(ImapSyncAttemptError::Other)?;
                    if !s_ok {
                        return Err(ImapSyncAttemptError::Other(imap_search_rejection_message(
                            &search_lines,
                            &s_line,
                        )));
                    }
                    search_all_ok = true;
                    all_uids = parse_imap_search_uids(&search_lines);
                    all_uids.sort_unstable();
                    all_uids.dedup();
                    let start_idx = all_uids.len().saturating_sub(MAX_IMAP_SYNC_MESSAGES);
                    initial_sync_done = start_idx == 0;
                    has_older_backfill = true;
                    let mut init_chunks: Vec<Vec<i64>> = all_uids[start_idx..]
                        .chunks(IMAP_FETCH_CHUNK_SIZE)
                        .map(|c| c.to_vec())
                        .collect();
                    init_chunks.reverse();
                    fetch_chunks.extend(init_chunks);
                }

                if !fetch_chunks.is_empty() {
                    for chunk in &fetch_chunks {
                        if sync_started.elapsed() >= sync_deadline {
                            if !is_warm_incremental || has_older_backfill {
                                initial_sync_done = false;
                            }
                            if fetched.is_empty() {
                                return Err(ImapSyncAttemptError::Other(
                                    "IMAP sync exceeded time budget.".to_owned(),
                                ));
                            }
                            break;
                        }
                        let uid_set = chunk
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",");
                        let f_tag = format!("A{next_tag_num:03}");
                        next_tag_num += 1;
                        let fetch_cmd = format!(
                            "{f_tag} UID FETCH {uid_set} (UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER] BODY.PEEK[TEXT]<0.{MAX_IMAP_BODY_SNIPPET_BYTES}>)\r\n"
                        );
                        wr.write_all(fetch_cmd.as_bytes())
                            .await
                            .map_err(|_| ImapSyncAttemptError::Other("IMAP UID FETCH failed.".to_owned()))?;
                        wr.flush()
                            .await
                            .map_err(|_| ImapSyncAttemptError::Other("IMAP UID FETCH failed.".to_owned()))?;
                        let (fetch_ok, items) = read_imap_fetch_items(&mut reader, &f_tag)
                            .await
                            .map_err(ImapSyncAttemptError::Other)?;
                        if fetch_ok {
                            fetched.extend(items);
                        } else {
                            let fb_tag = format!("A{next_tag_num:03}");
                            next_tag_num += 1;
                            let fallback_cmd = format!(
                                "{fb_tag} UID FETCH {uid_set} (UID FLAGS BODY.PEEK[])\r\n"
                            );
                            wr.write_all(fallback_cmd.as_bytes())
                                .await
                                .map_err(|_| ImapSyncAttemptError::Other("IMAP UID FETCH failed.".to_owned()))?;
                            wr.flush()
                                .await
                                .map_err(|_| ImapSyncAttemptError::Other("IMAP UID FETCH failed.".to_owned()))?;
                            let (fb_ok, fb_items) = read_imap_fetch_items(&mut reader, &fb_tag)
                                .await
                                .map_err(ImapSyncAttemptError::Other)?;
                            if fb_ok {
                                fetched.extend(fb_items);
                            } else {
                                return Err(ImapSyncAttemptError::Other(
                                    "IMAP UID FETCH rejected the message range.".to_owned(),
                                ));
                            }
                        }
                    }
                }

                // Lightweight FLAGS + existence reconciliation for cached window in warm mode.
                if is_warm_incremental && !cached_window_uids.is_empty() {
                    let mut seen_window_uids = HashSet::new();
                    let mut all_chunks_ok = true;
                    for chunk in cached_window_uids.chunks(IMAP_FETCH_CHUNK_SIZE) {
                        if sync_started.elapsed() >= sync_deadline {
                            all_chunks_ok = false;
                            break;
                        }
                        let uid_set = chunk
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",");
                        let fl_tag = format!("A{next_tag_num:03}");
                        next_tag_num += 1;
                        let fl_cmd = format!("{fl_tag} UID FETCH {uid_set} (UID FLAGS)\r\n");
                        wr.write_all(fl_cmd.as_bytes())
                            .await
                            .map_err(|_| ImapSyncAttemptError::Other("IMAP FLAGS fetch failed.".to_owned()))?;
                        wr.flush()
                            .await
                            .map_err(|_| ImapSyncAttemptError::Other("IMAP FLAGS fetch failed.".to_owned()))?;
                        let (fl_ok, fl_items) = read_imap_fetch_items(&mut reader, &fl_tag)
                            .await
                            .map_err(ImapSyncAttemptError::Other)?;
                        if !fl_ok {
                            all_chunks_ok = false;
                            break;
                        }
                        for item in fl_items {
                            if item.uid > 0 {
                                seen_window_uids.insert(item.uid);
                                let unread = !item
                                    .flags
                                    .iter()
                                    .any(|f| f.eq_ignore_ascii_case("\\Seen"));
                                let starred = item
                                    .flags
                                    .iter()
                                    .any(|f| f.eq_ignore_ascii_case("\\Flagged"));
                                flag_updates.push((item.uid, unread, starred));
                            }
                        }
                    }
                    if all_chunks_ok {
                        window_reconciled = true;
                        for &uid in &cached_window_uids {
                            if !seen_window_uids.contains(&uid) {
                                deleted_window_uids.push(uid);
                            }
                        }
                    }
                }
            }

            let mut listed_folders: Option<(String, Vec<FolderSpec>)> = None;
            if should_refresh_folders {
                let list_tag = format!("A{next_tag_num:03}");
                next_tag_num += 1;
                let list_cmd = format!("{list_tag} LIST \"\" \"*\"\r\n");
                if wr.write_all(list_cmd.as_bytes()).await.is_ok() && wr.flush().await.is_ok() {
                    if let Ok((true, _, list_lines)) =
                        read_imap_tagged_bounded_timeout(&mut reader, &list_tag, list_timeout).await
                    {
                        let (delim, parsed) = build_folder_specs_from_list(&list_lines);
                        if !parsed.is_empty() {
                            listed_folders = Some((delim, parsed));
                        }
                    }
                }
            }
            let logout_tag = format!("A{next_tag_num:03}");
            let _ = wr
                .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                .await;
            let _ = wr.flush().await;
            Ok((
                exists_count,
                server_uv,
                search_all_ok,
                all_uids,
                new_warm_uids,
                fetched,
                flag_updates,
                deleted_window_uids,
                window_reconciled,
                initial_sync_done,
                listed_folders,
            ))
        });

        match res {
            Ok((
                exists_count,
                server_uv,
                search_all_ok,
                all_uids,
                new_warm_uids,
                fetched,
                flag_updates,
                deleted_window_uids,
                window_reconciled,
                initial_sync_done,
                listed_folders,
            )) => {
                let eff_uv = if server_uv > 0 {
                    server_uv
                } else if prev_uv > 0 {
                    prev_uv
                } else {
                    1
                };
                let now = effective_now_ms(&overrides);
                let is_inbox_warm = folder_id.eq_ignore_ascii_case("INBOX")
                    && !(prev_uv > 0 && server_uv > 0 && prev_uv != server_uv)
                    && !new_warm_uids.is_empty();
                let uid_internaldate: HashMap<i64, i64> = if is_inbox_warm {
                    fetched
                        .iter()
                        .filter_map(|raw| {
                            raw.internal_date_ms
                                .filter(|&ts| ts > 0 && new_warm_uids.contains(&raw.uid))
                                .map(|ts| (raw.uid, ts))
                        })
                        .collect()
                } else {
                    HashMap::new()
                };
                let rows: Vec<OwnedImapRow> = fetched
                    .into_iter()
                    .map(|raw| {
                        let mut row =
                            convert_imap_fetched_row(&account.id, folder_id, eff_uv, now, raw);
                        if folder_is_drafts {
                            row.is_draft = true;
                        }
                        row
                    })
                    .collect();
                let known_other_folder_rfcs: HashSet<String> = if is_inbox_warm
                    && !uid_internaldate.is_empty()
                    && table_exists(db, "messages")
                {
                    rows.iter()
                            .filter(|r| new_warm_uids.contains(&r.uid))
                            .filter_map(|r| r.rfc_id.as_deref())
                            .filter(|rfc| !rfc.trim().is_empty())
                            .filter(|rfc| {
                                db.query_row(
                                    "SELECT 1 FROM messages
                                     WHERE account_id = ?1 AND folder_path != ?2 AND rfc_message_id = ?3
                                     LIMIT 1",
                                    params![account.id, folder_id, rfc],
                                    |_| Ok(1),
                                )
                                .optional()
                                .unwrap_or(None)
                                .is_some()
                            })
                            .map(str::to_owned)
                            .collect()
                } else {
                    HashSet::new()
                };
                let all_set: HashSet<i64> = all_uids.into_iter().collect();
                reconcile_imap_folder_sync_detailed(
                    db,
                    &account.id,
                    folder_id,
                    exists_count,
                    eff_uv,
                    prev_uv,
                    search_all_ok,
                    &all_set,
                    &rows,
                    &flag_updates,
                    &deleted_window_uids,
                    window_reconciled,
                    Some(initial_sync_done),
                    now,
                )
                .map_err(SyncError::sync)?;
                if let Some((delim, listed)) = listed_folders {
                    let _ = reconcile_imap_folder_list(db, &account.id, &delim, &listed);
                    mark_imap_folder_list_refreshed(&account.id, now);
                }
                if account.auth_error.is_some() {
                    set_auth_error(db, &account.id, None);
                }
                if let Some(planner) = rule_planner {
                    execute_imap_on_sync_rules_with_prev_uv(
                        host, db, account, folder_id, prev_uv, eff_uv, &all_set, &rows, planner,
                    );
                }
                let mut new_inbox_arrivals = Vec::new();
                if is_inbox_warm && !uid_internaldate.is_empty() && table_exists(db, "messages") {
                    for (&uid, &recv_ms) in &uid_internaldate {
                        if let Ok(Some((msg_id, from_disp, from_addr, subj, snip, rfc_id))) = db
                            .query_row(
                                "SELECT id, COALESCE(from_display_name, ''), COALESCE(from_addr, ''),
                                        COALESCE(subject, ''), COALESCE(snippet, ''), rfc_message_id
                                 FROM messages
                                 WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4
                                   AND COALESCE(unread, 0) != 0
                                   AND COALESCE(is_draft, 0) = 0
                                   AND COALESCE(draft_pending, 0) = 0
                                 ORDER BY rowid ASC LIMIT 1",
                                params![account.id, folder_id, uid, eff_uv],
                                |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, String>(2)?,
                                        r.get::<_, String>(3)?,
                                        r.get::<_, String>(4)?,
                                        r.get::<_, Option<String>>(5)?,
                                    ))
                                },
                            )
                            .optional()
                        {
                            if rfc_id
                                .as_deref()
                                .is_some_and(|rfc| known_other_folder_rfcs.contains(rfc))
                            {
                                continue;
                            }
                            let sender = if !from_disp.trim().is_empty() {
                                from_disp
                            } else {
                                from_addr
                            };
                            new_inbox_arrivals.push(InboxArrival {
                                account_id: account.id.clone(),
                                folder_id: folder_id.to_owned(),
                                message_id: msg_id,
                                dedup_key: format!("INBOX:{eff_uv}:{uid}"),
                                provider_received_ms: recv_ms,
                                from_display: sender,
                                subject: subj,
                                snippet: snip,
                            });
                        }
                    }
                }
                return Ok(FolderSyncOutcome {
                    initial_sync_done,
                    new_inbox_arrivals,
                });
            }
            Err(ImapSyncAttemptError::Auth(_msg)) if retry.on_login_rejected(can_renew) => {
                let failed_tok = used_oauth_token.as_deref().unwrap_or("");
                force_imap_oauth_retry_with_db(host, db, account, failed_tok, &overrides)?;
            }
            Err(ImapSyncAttemptError::Auth(_)) if account.auth_kind == "oauth2" => {
                set_auth_error(db, &account.id, Some(REAUTH_PROMPT));
                return Err(SyncError::new("needs_auth", REAUTH_PROMPT));
            }
            Err(ImapSyncAttemptError::Auth(msg)) => {
                return Err(SyncError::new("auth", msg));
            }
            Err(ImapSyncAttemptError::SelectRejected(msg, listed_opt)) => {
                if let Some((delim, listed)) = listed_opt {
                    let _ = reconcile_imap_folder_list(db, &account.id, &delim, &listed);
                    mark_imap_folder_list_refreshed(&account.id, effective_now_ms(&overrides));
                }
                return Err(SyncError::sync(msg));
            }
            Err(ImapSyncAttemptError::Other(msg)) => return Err(SyncError::sync(msg)),
        }
    }
}

/// On-demand bounded full body fetch for `mail:openEmail` (`Z1-06`).
/// Opens SQLite only briefly before and after network I/O (never across await).
pub fn fetch_full_email_body(
    host: &mut dyn SpokeHost,
    account_id: &str,
    email_id: &str,
    max_bytes: usize,
) -> Result<(), Value> {
    let cap = max_bytes.clamp(1024, MAX_ON_DEMAND_BODY_BYTES);
    let overrides = TestLoopbackEndpoints::from_env();
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());

    let (account, folder_path, uid, uid_validity, gmail_id_opt, _is_draft, draft_pending) = {
        let db = open_mail_db(host.profile_dir())?;
        let Some(account) = account_by_id(&db, account_id) else {
            return Err(fail("not-found", "Mailbox account is unavailable."));
        };
        if !table_exists(&db, "messages") {
            return Err(fail(
                "email-gone",
                "That message is no longer in this mailbox.",
            ));
        }
        let mcols = table_columns(&db, "messages");
        let gid_expr = if mcols.contains("gmail_id") {
            "gmail_id"
        } else {
            "NULL"
        };
        let draft_expr = if mcols.contains("is_draft") {
            "COALESCE(is_draft, 0)"
        } else {
            "0"
        };
        let pending_expr = if mcols.contains("draft_pending") {
            "COALESCE(draft_pending, 0)"
        } else {
            "0"
        };
        let uid_expr = if mcols.contains("uid") {
            "COALESCE(uid, 0)"
        } else {
            "0"
        };
        let uv_expr = if mcols.contains("uid_validity") {
            "COALESCE(uid_validity, 0)"
        } else {
            "0"
        };
        let sql = format!(
            "SELECT COALESCE(folder_path, ''), {uid_expr}, {uv_expr}, {gid_expr}, {draft_expr}, {pending_expr}
             FROM messages WHERE id = ?1 AND account_id = ?2 LIMIT 1"
        );
        let row = db
            .query_row(&sql, params![email_id, account_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)? != 0,
                    r.get::<_, i64>(5)? != 0,
                ))
            })
            .optional()
            .map_err(|_| fail("mail_db", "Message lookup failed."))?
            .ok_or_else(|| fail("email-gone", "That message is no longer in this mailbox."))?;
        (account, row.0, row.1, row.2, row.3, row.4, row.5)
    };

    if draft_pending {
        return Err(fail("invalid", "Draft messages are edited locally."));
    }

    struct FetchedBodyResult {
        text_body: String,
        html_body: Option<String>,
        has_attachments: bool,
        attachments_json: String,
        cc_json: String,
        in_reply_to: Option<String>,
        recipient_headers_json: String,
        list_unsubscribe_json: Option<String>,
        decoded_attachments: Vec<DecodedAttachmentBytes>,
    }

    let fetched = if account.mail_transport == "gmail_api" {
        let gid = gmail_id_opt
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| fail("not-found", "Message provider ID is unavailable."))?;
        let (key, blob_opt) = select_secret_key(host, &account, "imap", cid);
        let mut blob = blob_opt.ok_or_else(|| {
            if let Ok(db) = open_mail_db(host.profile_dir()) {
                set_auth_error(&db, &account.id, Some(REAUTH_PROMPT));
            }
            fail("needs_auth", REAUTH_PROMPT)
        })?;
        let is_loopback = overrides
            .gmail_port
            .or(overrides.api_port)
            .or(overrides.token_port)
            .is_some();
        let session = HttpSession::new(Duration::from_secs(15), Policy::none(), !is_loopback)
            .map_err(|_| fail("sync", "HTTP client error."))?;
        {
            let db = open_mail_db(host.profile_dir())?;
            blob = ensure_fresh_oauth_token_with_session(
                host,
                &db,
                &account,
                &key,
                &blob,
                &overrides,
                Some(&session),
            )?;
        }
        let base = if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
            format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        } else {
            "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
        };
        let mut refreshed_401 = false;
        let http_cap = cap.saturating_add(cap / 2).saturating_add(65_536);
        let detail_opt = {
            let db = open_mail_db(host.profile_dir())?;
            fetch_gmail_message_detail_with_retry(
                host,
                &db,
                &account,
                &key,
                &mut blob,
                &overrides,
                &session,
                &mut refreshed_401,
                &base,
                &gid,
                "full",
                None,
                http_cap,
                is_loopback,
            )
            .map_err(|e| fail(e.code, &e.message))?
        };
        let detail = detail_opt
            .ok_or_else(|| fail("email-gone", "That message is no longer on the server."))?;
        let header_pairs: Vec<(&str, &str)> = detail["payload"]["headers"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|h| Some((h["name"].as_str()?, h["value"].as_str()?)))
                    .collect()
            })
            .unwrap_or_default();
        let cc_json = extract_cc_json(header_pairs.iter().copied());
        let in_reply_to = extract_in_reply_to(header_pairs.iter().copied());
        let recipient_headers_json = build_recipient_headers_json(header_pairs.iter().copied());
        let list_unsubscribe_json = Some(extract_list_unsubscribe_json_from_pairs(
            header_pairs.iter().copied(),
            overrides.dkim_verify_port.is_some(),
        ));
        let mut text_body = String::new();
        let mut html_body = String::new();
        let mut attachments = Vec::new();
        let mut inline_cid = InlineCidCollector::default();
        let mut decoded_attachments = Vec::new();
        extract_gmail_mime_parts_full(
            &detail["payload"],
            true,
            0,
            &mut text_body,
            &mut html_body,
            &mut attachments,
            Some(&mut inline_cid),
            Some(&mut decoded_attachments),
        );
        if text_body.len() > cap || html_body.len() > cap {
            return Err(fail(
                "source-limit",
                "Message body exceeded the 3 MiB download limit.",
            ));
        }
        if !html_body.is_empty() && !inline_cid.pending_gmail.is_empty() {
            let pending = std::mem::take(&mut inline_cid.pending_gmail);
            for (cid_key, norm_mime, att_id) in pending {
                if inline_cid.total_bytes >= MAX_INLINE_CID_TOTAL_BYTES {
                    break;
                }
                if !html_references_cid(&html_body, &cid_key) {
                    continue;
                }
                if let Ok(mut att_url) = url::Url::parse(&format!("{base}/messages")) {
                    if let Ok(mut segs) = att_url.path_segments_mut() {
                        segs.push(&gid);
                        segs.push("attachments");
                        segs.push(&att_id);
                    }
                    let att_url_str = att_url.to_string();
                    if let Ok(db) = open_mail_db(host.profile_dir()) {
                        if let Ok((_, Some(att_json))) = fetch_gmail_json_with_auth_retry(
                            host,
                            &db,
                            &account,
                            &key,
                            &mut blob,
                            &overrides,
                            &session,
                            &mut refreshed_401,
                            &att_url_str,
                            "Gmail inline attachment",
                        ) {
                            if let Some(encoded) =
                                att_json["data"].as_str().filter(|s| !s.is_empty())
                            {
                                if let Some(raw_bytes) = decode_gmail_base64url(encoded) {
                                    inline_cid.try_insert_bytes(&cid_key, norm_mime, &raw_bytes);
                                }
                            }
                        }
                    }
                }
            }
        }
        if !html_body.is_empty() && !inline_cid.images.is_empty() {
            html_body = replace_cid_images_in_html(&html_body, &inline_cid.images);
        }
        if text_body.is_empty() && !html_body.is_empty() {
            text_body = strip_html_tags(&html_body);
        }
        if text_body.is_empty() && html_body.is_empty() {
            text_body = detail["snippet"].as_str().unwrap_or("").to_owned();
        }
        let has_attachments = !attachments.is_empty();
        let attachments_json =
            serde_json::to_string(&attachments).unwrap_or_else(|_| "[]".to_owned());
        FetchedBodyResult {
            text_body,
            html_body: (!html_body.is_empty()).then_some(html_body),
            has_attachments,
            attachments_json,
            cc_json,
            in_reply_to,
            recipient_headers_json,
            list_unsubscribe_json,
            decoded_attachments,
        }
    } else {
        if uid <= 0 || folder_path.trim().is_empty() || has_imap_control_chars(&folder_path) {
            return Err(fail("not-found", "IMAP message location is unavailable."));
        }
        let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
        let port = overrides.imap_port.unwrap_or(account.imap_port);
        let mut retry = ImapLoginRetry::default();
        loop {
            let (auth_cmd, used_oauth_token) = {
                let db = open_mail_db(host.profile_dir())?;
                imap_auth_command(host, &db, &account, &overrides)
                    .map_err(|e| fail(e.code, &e.message))?
            };
            let can_renew = used_oauth_token.is_some();
            let rt = tokio_rt().map_err(|_| fail("sync", "Runtime error."))?;
            enum FullBodyImapErr {
                Auth(String),
                Code(&'static str, String),
            }
            let max_resp = cap.saturating_add(65_536);
            let res = rt.block_on(async {
                let (mut reader, mut wr, _caps) = connect_imap_stream(
                    &account.imap_host,
                    port,
                    account.imap_port,
                    account.imap_tls,
                    is_loopback,
                )
                .await
                .map_err(|m| FullBodyImapErr::Code("provider_unavailable", m))?;
                authenticate_imap_session(&mut reader, &mut wr, &auth_cmd)
                    .await
                    .map_err(|(_, m)| FullBodyImapErr::Auth(m))?;

                let select_cmd =
                    format!("A002 SELECT \"{}\"\r\n", escape_imap_quoted(&folder_path));
                wr.write_all(select_cmd.as_bytes()).await.map_err(|_| {
                    FullBodyImapErr::Code("provider_unavailable", "IMAP SELECT failed.".into())
                })?;
                wr.flush().await.map_err(|_| {
                    FullBodyImapErr::Code("provider_unavailable", "IMAP SELECT failed.".into())
                })?;
                let (select_ok, _, select_lines) = read_imap_tagged_bounded(&mut reader, "A002")
                    .await
                    .map_err(|m| FullBodyImapErr::Code("provider_unavailable", m))?;
                if !select_ok {
                    let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
                    let _ = wr.flush().await;
                    return Err(FullBodyImapErr::Code(
                        "email-gone",
                        "Folder is no longer available on the server.".into(),
                    ));
                }
                if uid_validity > 0 {
                    if let Some(srv_uv) = extract_imap_uidvalidity(&select_lines) {
                        if srv_uv != uid_validity {
                            let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
                            let _ = wr.flush().await;
                            return Err(FullBodyImapErr::Code(
                                "message_changed",
                                "Mailbox UIDVALIDITY changed; refresh the folder.".into(),
                            ));
                        }
                    }
                }

                let fetch_cmd =
                    format!("A003 UID FETCH {uid} (UID FLAGS RFC822.SIZE BODY.PEEK[])\r\n");
                wr.write_all(fetch_cmd.as_bytes()).await.map_err(|_| {
                    FullBodyImapErr::Code("provider_unavailable", "IMAP UID FETCH failed.".into())
                })?;
                wr.flush().await.map_err(|_| {
                    FullBodyImapErr::Code("provider_unavailable", "IMAP UID FETCH failed.".into())
                })?;
                let (f_ok, items) = read_imap_fetch_items_bounded(&mut reader, "A003", max_resp)
                    .await
                    .map_err(|m| {
                        if m.contains("exceeded size limit") {
                            FullBodyImapErr::Code(
                                "source-limit",
                                "Message exceeded the 3 MiB download limit.".into(),
                            )
                        } else {
                            FullBodyImapErr::Code("provider_unavailable", m)
                        }
                    })?;
                let _ = wr.write_all(b"A004 LOGOUT\r\n").await;
                let _ = wr.flush().await;
                if !f_ok {
                    return Err(FullBodyImapErr::Code(
                        "download_failed",
                        "IMAP server rejected full message fetch.".into(),
                    ));
                }
                let item = items.into_iter().find(|i| i.uid == uid).ok_or_else(|| {
                    FullBodyImapErr::Code(
                        "email-gone",
                        "That message is no longer on the server.".into(),
                    )
                })?;
                if item.rfc822_size > cap || item.full_bytes.len() > cap {
                    return Err(FullBodyImapErr::Code(
                        "source-limit",
                        "Message exceeded the 3 MiB download limit.".into(),
                    ));
                }
                Ok(item)
            });

            match res {
                Ok(raw) => {
                    let now = effective_now_ms(&overrides);
                    let eff_uv = if uid_validity > 0 { uid_validity } else { 1 };
                    let converted =
                        convert_imap_fetched_row(&account.id, &folder_path, eff_uv, now, raw);
                    break FetchedBodyResult {
                        text_body: converted.text_body,
                        html_body: converted.html_body,
                        has_attachments: converted.has_attachments,
                        attachments_json: converted.attachments_json,
                        cc_json: converted.cc_json,
                        in_reply_to: converted.in_reply_to,
                        recipient_headers_json: converted.recipient_headers_json,
                        list_unsubscribe_json: converted.list_unsubscribe_json,
                        decoded_attachments: converted.decoded_attachments,
                    };
                }
                Err(FullBodyImapErr::Auth(_)) if retry.on_login_rejected(can_renew) => {
                    let failed_tok = used_oauth_token.as_deref().unwrap_or("");
                    let db = open_mail_db(host.profile_dir())?;
                    force_imap_oauth_retry_with_db(host, &db, &account, failed_tok, &overrides)
                        .map_err(|e| fail(e.code, &e.message))?;
                }
                Err(FullBodyImapErr::Auth(_)) if account.auth_kind == "oauth2" => {
                    if let Ok(db) = open_mail_db(host.profile_dir()) {
                        set_auth_error(&db, &account.id, Some(REAUTH_PROMPT));
                    }
                    return Err(fail("needs_auth", REAUTH_PROMPT));
                }
                Err(FullBodyImapErr::Auth(m)) => return Err(fail("auth", &m)),
                Err(FullBodyImapErr::Code(code, m)) => return Err(fail(code, &m)),
            }
        }
    };

    // Persist downloaded full body cleanly in a brief RW transaction.
    let db = open_mail_db(host.profile_dir())?;
    ensure_messages_sync_columns(&db);
    let mcols = table_columns(&db, "messages");
    let has_body = i64::from(
        !fetched.text_body.is_empty() || fetched.html_body.as_ref().is_some_and(|h| !h.is_empty()),
    );
    let mut sets = vec!["text_body = ?1".to_owned()];
    let mut vals: Vec<rusqlite::types::Value> = vec![fetched.text_body.into()];
    if mcols.contains("html_body") {
        vals.push(fetched.html_body.into());
        sets.push(format!("html_body = ?{}", vals.len()));
    }
    if mcols.contains("has_body") {
        vals.push(has_body.into());
        sets.push(format!("has_body = ?{}", vals.len()));
    }
    if mcols.contains("body_complete") {
        vals.push(1i64.into());
        sets.push(format!("body_complete = ?{}", vals.len()));
    }
    if mcols.contains("body_warning") {
        vals.push("".to_owned().into());
        sets.push(format!("body_warning = ?{}", vals.len()));
    }
    if mcols.contains("cc_json") {
        vals.push(fetched.cc_json.into());
        sets.push(format!("cc_json = ?{}", vals.len()));
    }
    if mcols.contains("in_reply_to") {
        vals.push(fetched.in_reply_to.into());
        let p = vals.len();
        sets.push(format!("in_reply_to = COALESCE(?{p}, in_reply_to)"));
    }
    if mcols.contains("recipient_headers_json") {
        vals.push(fetched.recipient_headers_json.into());
        sets.push(format!("recipient_headers_json = ?{}", vals.len()));
    }
    if mcols.contains("has_attachments") {
        vals.push(i64::from(fetched.has_attachments).into());
        let p = vals.len();
        sets.push(format!(
            "has_attachments = CASE WHEN ?{p} != 0 THEN 1 ELSE COALESCE(has_attachments, 0) END"
        ));
    }
    if mcols.contains("attachments_json") {
        vals.push(fetched.attachments_json.into());
        let p = vals.len();
        sets.push(format!(
            "attachments_json = CASE WHEN ?{p} != '[]' AND ?{p} != '' THEN ?{p} ELSE COALESCE(attachments_json, '[]') END"
        ));
    }
    if mcols.contains("list_unsubscribe_json") {
        if let Some(lu) = fetched.list_unsubscribe_json {
            vals.push(lu.into());
            sets.push(format!("list_unsubscribe_json = ?{}", vals.len()));
        }
    }
    vals.push(email_id.to_owned().into());
    let id_p = vals.len();
    vals.push(account_id.to_owned().into());
    let acct_p = vals.len();
    let pending_guard = if mcols.contains("draft_pending") {
        "AND COALESCE(draft_pending, 0) = 0"
    } else {
        ""
    };
    let update_sql = format!(
        "UPDATE messages SET {} WHERE id = ?{id_p} AND account_id = ?{acct_p} {pending_guard}",
        sets.join(", ")
    );
    db.execute(&update_sql, rusqlite::params_from_iter(vals))
        .map_err(|_| fail("mail_db", "Could not persist downloaded message body."))?;
    if !fetched.decoded_attachments.is_empty() {
        upsert_attachment_bytes_batch(&db, account_id, email_id, &fetched.decoded_attachments);
    }
    Ok(())
}

pub fn grant_rules(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    grant_purpose(host, payload, Purpose::Rules)
}

fn existing_attachment_ids_for_message(
    db: &rusqlite::Connection,
    account_id: &str,
    email_id: &str,
) -> HashSet<String> {
    let mut found = HashSet::new();
    for table in ["attachment_bytes", "zip_attachments"] {
        if !table_exists(db, table) {
            continue;
        }
        let sql = format!(
            "SELECT attachment_id FROM main.{table} WHERE account_id COLLATE BINARY = ?1 AND email_id COLLATE BINARY = ?2"
        );
        if let Ok(mut stmt) = db.prepare(&sql) {
            if let Ok(rows) =
                stmt.query_map(params![account_id, email_id], |r| r.get::<_, String>(0))
            {
                for id in rows.flatten() {
                    found.insert(id);
                }
            }
        }
    }
    found
}

fn is_valid_imap_section_path(sec: &str) -> bool {
    !sec.is_empty()
        && !sec.starts_with('.')
        && !sec.ends_with('.')
        && !sec.contains("..")
        && sec.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

pub fn ensure_attachment_bytes_cached(
    host: &mut dyn SpokeHost,
    account_id: &str,
    email_id: &str,
    attachment_ids: Option<&[String]>,
) -> Result<(), Value> {
    let overrides = TestLoopbackEndpoints::from_env();
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());

    let (account, folder_path, uid, uid_validity, gmail_id_opt, attachments_json, draft_pending) = {
        let db = open_mail_db(host.profile_dir())?;
        let Some(account) = account_by_id(&db, account_id) else {
            return Err(fail("not-found", "Mailbox account is unavailable."));
        };
        if !table_exists(&db, "messages") {
            return Err(fail(
                "email-gone",
                "That message is no longer in this mailbox.",
            ));
        }
        let mcols = table_columns(&db, "messages");
        let gid_expr = if mcols.contains("gmail_id") {
            "gmail_id"
        } else {
            "NULL"
        };
        let att_expr = if mcols.contains("attachments_json") {
            "COALESCE(attachments_json, '[]')"
        } else {
            "'[]'"
        };
        let pending_expr = if mcols.contains("draft_pending") {
            "COALESCE(draft_pending, 0)"
        } else {
            "0"
        };
        let uid_expr = if mcols.contains("uid") {
            "COALESCE(uid, 0)"
        } else {
            "0"
        };
        let uv_expr = if mcols.contains("uid_validity") {
            "COALESCE(uid_validity, 0)"
        } else {
            "0"
        };
        let sql = format!(
            "SELECT COALESCE(folder_path, ''), {uid_expr}, {uv_expr}, {gid_expr}, {att_expr}, {pending_expr}
             FROM messages WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2 LIMIT 1"
        );
        let row = db
            .query_row(&sql, params![email_id, account_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)? != 0,
                ))
            })
            .optional()
            .map_err(|_| fail("mail_db", "Message lookup failed."))?
            .ok_or_else(|| fail("email-gone", "That message is no longer in this mailbox."))?;
        (account, row.0, row.1, row.2, row.3, row.4, row.5)
    };

    if draft_pending {
        return Ok(());
    }
    let meta_list: Vec<Value> = serde_json::from_str(&attachments_json).unwrap_or_default();
    if meta_list.is_empty() {
        return Ok(());
    }

    let wanted_ids: Option<HashSet<&str>> =
        attachment_ids.map(|ids| ids.iter().map(String::as_str).collect());
    struct TargetAtt {
        att_id: String,
        part_id: String,
        provider_att_id: String,
        filename: String,
        mime: String,
        encoding: String,
        size: i64,
    }
    let existing = {
        let db = open_mail_db(host.profile_dir())?;
        existing_attachment_ids_for_message(&db, account_id, email_id)
    };

    let mut missing = Vec::new();
    for att in &meta_list {
        let att_id = att["id"].as_str().unwrap_or("").trim();
        let part_id = att["partId"].as_str().unwrap_or(att_id).trim();
        let provider_att_id = att["providerAttachmentId"]
            .as_str()
            .or_else(|| att["attachmentId"].as_str())
            .unwrap_or("")
            .trim();
        if att_id.is_empty() {
            continue;
        }
        if let Some(ref filter_set) = wanted_ids {
            let matches_filter = filter_set.contains(att_id)
                || (!part_id.is_empty() && filter_set.contains(part_id))
                || (!provider_att_id.is_empty() && filter_set.contains(provider_att_id));
            if !matches_filter {
                continue;
            }
        }
        if existing.contains(att_id) {
            continue;
        }
        if att
            .get("storageUrl")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("local:"))
            || att.get("dataBase64").and_then(Value::as_str).is_some()
        {
            continue;
        }
        let size = att["size"].as_i64().unwrap_or(0);
        if size > MAX_ATTACHMENT_BYTES_CACHE as i64 {
            return Err(fail(
                "too-large",
                "This attachment exceeds the 25 MiB download limit.",
            ));
        }
        missing.push(TargetAtt {
            att_id: att_id.to_owned(),
            part_id: part_id.to_owned(),
            provider_att_id: provider_att_id.to_owned(),
            filename: att["filename"].as_str().unwrap_or("attachment").to_owned(),
            mime: att["mimeType"]
                .as_str()
                .unwrap_or("application/octet-stream")
                .to_owned(),
            encoding: att["encoding"].as_str().unwrap_or("").to_owned(),
            size,
        });
    }
    if missing.is_empty() {
        return Ok(());
    }
    if !is_online() {
        return Err(fail(
            "offline",
            "Connect to the internet to download this attachment.",
        ));
    }

    let mut fetched_items: Vec<DecodedAttachmentBytes> = Vec::with_capacity(missing.len());
    if account.mail_transport == "gmail_api" {
        let gid = gmail_id_opt
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| fail("not-found", "Message provider ID is unavailable."))?;
        let (key, blob_opt) = select_secret_key(host, &account, "imap", cid);
        let mut blob = blob_opt.ok_or_else(|| fail("needs_auth", REAUTH_PROMPT))?;
        let is_loopback = overrides
            .gmail_port
            .or(overrides.api_port)
            .or(overrides.token_port)
            .is_some();
        let session = HttpSession::new(Duration::from_secs(20), Policy::none(), !is_loopback)
            .map_err(|_| fail("sync", "HTTP client error."))?;
        {
            let db = open_mail_db(host.profile_dir())?;
            blob = ensure_fresh_oauth_token_with_session(
                host,
                &db,
                &account,
                &key,
                &blob,
                &overrides,
                Some(&session),
            )?;
        }
        let base = if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
            format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        } else {
            "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
        };
        let mut refreshed_401 = false;
        let need_full_lookup = missing.iter().any(|t| t.provider_att_id.is_empty());
        let mut resolved_inline: HashMap<String, Vec<u8>> = HashMap::new();
        let mut resolved_provider_ids: HashMap<String, String> = HashMap::new();
        if need_full_lookup {
            let detail_opt = {
                let db = open_mail_db(host.profile_dir())?;
                fetch_gmail_message_detail_with_retry(
                    host,
                    &db,
                    &account,
                    &key,
                    &mut blob,
                    &overrides,
                    &session,
                    &mut refreshed_401,
                    &base,
                    &gid,
                    "full",
                    None,
                    MAX_ATTACHMENT_RAW_RESPONSE_BYTES,
                    is_loopback,
                )
                .map_err(|e| fail(e.code, &e.message))?
            };
            if let Some(detail) = detail_opt {
                let mut _unused_t = String::new();
                let mut _unused_h = String::new();
                let mut full_atts = Vec::new();
                let mut full_decoded = Vec::new();
                extract_gmail_mime_parts_full(
                    &detail["payload"],
                    true,
                    0,
                    &mut _unused_t,
                    &mut _unused_h,
                    &mut full_atts,
                    None,
                    Some(&mut full_decoded),
                );
                for item in full_decoded {
                    resolved_inline.insert(item.attachment_id, item.data);
                }
                for a in full_atts {
                    if let (Some(id), Some(pid)) = (
                        a["id"].as_str(),
                        a["providerAttachmentId"]
                            .as_str()
                            .or_else(|| a["attachmentId"].as_str()),
                    ) {
                        resolved_provider_ids.insert(id.to_owned(), pid.to_owned());
                    }
                }
            }
        }
        for target in &missing {
            if let Some(data) = resolved_inline.remove(&target.att_id) {
                if data.len() <= MAX_ATTACHMENT_BYTES_CACHE {
                    fetched_items.push(DecodedAttachmentBytes {
                        attachment_id: target.att_id.clone(),
                        filename: target.filename.clone(),
                        mime: target.mime.clone(),
                        data,
                    });
                    continue;
                }
            }
            let pat = if !target.provider_att_id.is_empty() {
                target.provider_att_id.as_str()
            } else if let Some(found) = resolved_provider_ids.get(&target.att_id) {
                found.as_str()
            } else {
                continue;
            };
            let mut att_url = url::Url::parse(&format!("{base}/messages"))
                .map_err(|_| fail("sync", "Invalid Gmail attachment URL."))?;
            {
                let mut segs = att_url
                    .path_segments_mut()
                    .map_err(|_| fail("sync", "Invalid Gmail attachment URL."))?;
                segs.push(&gid);
                segs.push("attachments");
                segs.push(pat);
            }
            let att_url_str = att_url.to_string();
            let db = open_mail_db(host.profile_dir())?;
            let (_, att_json_opt) = fetch_gmail_json_with_auth_retry_bounded(
                host,
                &db,
                &account,
                &key,
                &mut blob,
                &overrides,
                &session,
                &mut refreshed_401,
                &att_url_str,
                "Gmail attachment download",
                MAX_ATTACHMENT_RAW_RESPONSE_BYTES,
            )
            .map_err(|e| fail(e.code, &e.message))?;
            if let Some(att_json) = att_json_opt {
                if let Some(encoded) = att_json["data"].as_str().filter(|s| !s.is_empty()) {
                    let raw_bytes = decode_gmail_base64url(encoded).ok_or_else(|| {
                        fail("download_failed", "Could not decode attachment data.")
                    })?;
                    if raw_bytes.len() > MAX_ATTACHMENT_BYTES_CACHE {
                        return Err(fail(
                            "too-large",
                            "This attachment exceeds the 25 MiB download limit.",
                        ));
                    }
                    fetched_items.push(DecodedAttachmentBytes {
                        attachment_id: target.att_id.clone(),
                        filename: target.filename.clone(),
                        mime: target.mime.clone(),
                        data: raw_bytes,
                    });
                }
            }
        }
    } else {
        if uid <= 0 || folder_path.trim().is_empty() || has_imap_control_chars(&folder_path) {
            return Err(fail("not-found", "IMAP message location is unavailable."));
        }
        let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
        let port = overrides.imap_port.unwrap_or(account.imap_port);
        let mut retry = ImapLoginRetry::default();
        loop {
            let (auth_cmd, used_oauth_token) = {
                let db = open_mail_db(host.profile_dir())?;
                imap_auth_command(host, &db, &account, &overrides)
                    .map_err(|e| fail(e.code, &e.message))?
            };
            let can_renew = used_oauth_token.is_some();
            let rt = tokio_rt().map_err(|_| fail("sync", "Runtime error."))?;
            enum AttImapErr {
                Auth(String),
                Code(&'static str, String),
            }
            let res = rt.block_on(async {
                let (mut reader, mut wr, _caps) = connect_imap_stream(
                    &account.imap_host,
                    port,
                    account.imap_port,
                    account.imap_tls,
                    is_loopback,
                )
                .await
                .map_err(|m| AttImapErr::Code("provider_unavailable", m))?;
                authenticate_imap_session(&mut reader, &mut wr, &auth_cmd)
                    .await
                    .map_err(|(_, m)| AttImapErr::Auth(m))?;

                let select_cmd =
                    format!("A002 SELECT \"{}\"\r\n", escape_imap_quoted(&folder_path));
                wr.write_all(select_cmd.as_bytes()).await.map_err(|_| {
                    AttImapErr::Code("provider_unavailable", "IMAP SELECT failed.".into())
                })?;
                wr.flush().await.map_err(|_| {
                    AttImapErr::Code("provider_unavailable", "IMAP SELECT failed.".into())
                })?;
                let (select_ok, _, select_lines) = read_imap_tagged_bounded(&mut reader, "A002")
                    .await
                    .map_err(|m| AttImapErr::Code("provider_unavailable", m))?;
                if !select_ok {
                    let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
                    let _ = wr.flush().await;
                    return Err(AttImapErr::Code(
                        "email-gone",
                        "Folder is no longer available on the server.".into(),
                    ));
                }
                if uid_validity > 0 {
                    if let Some(srv_uv) = extract_imap_uidvalidity(&select_lines) {
                        if srv_uv != uid_validity {
                            let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
                            let _ = wr.flush().await;
                            return Err(AttImapErr::Code(
                                "message_changed",
                                "Mailbox UIDVALIDITY changed; refresh the folder.".into(),
                            ));
                        }
                    }
                }

                let mut out_items = Vec::new();
                let mut need_full_fallback = false;
                let mut next_tag = 3usize;

                for target in &missing {
                    let sec = target.part_id.trim();
                    if !is_valid_imap_section_path(sec) {
                        need_full_fallback = true;
                        continue;
                    }
                    let tag = format!("A{next_tag:03}");
                    next_tag += 1;
                    let cmd = if target.encoding.trim().is_empty() {
                        format!(
                            "{tag} UID FETCH {uid} (UID BODY.PEEK[{sec}.MIME] BODY.PEEK[{sec}])\r\n"
                        )
                    } else {
                        format!("{tag} UID FETCH {uid} (UID BODY.PEEK[{sec}])\r\n")
                    };
                    wr.write_all(cmd.as_bytes()).await.map_err(|_| {
                        AttImapErr::Code("provider_unavailable", "IMAP attachment fetch failed.".into())
                    })?;
                    wr.flush().await.map_err(|_| {
                        AttImapErr::Code("provider_unavailable", "IMAP attachment fetch failed.".into())
                    })?;
                    let (f_ok, items) = read_imap_fetch_items_bounded(
                        &mut reader,
                        &tag,
                        MAX_ATTACHMENT_RAW_RESPONSE_BYTES,
                    )
                    .await
                    .map_err(|m| {
                        if m.contains("exceeded size limit") {
                            AttImapErr::Code(
                                "too-large",
                                "This attachment exceeds the 35 MiB download limit.".into(),
                            )
                        } else {
                            AttImapErr::Code("provider_unavailable", m)
                        }
                    })?;
                    let sec_upper = sec.to_ascii_uppercase();
                    let mime_sec_upper = format!("{sec_upper}.MIME");
                    if let Some(item) = f_ok
                        .then(|| items.into_iter().find(|i| i.uid == uid))
                        .flatten()
                    {
                        if let Some(sec_bytes) = item.sections.get(&sec_upper) {
                            let cte = if !target.encoding.trim().is_empty() {
                                target.encoding.clone()
                            } else if let Some(mime_hdr_bytes) = item.sections.get(&mime_sec_upper) {
                                parse_rfc5322_headers(mime_hdr_bytes)
                                    .into_iter()
                                    .find(|(k, _)| k == "content-transfer-encoding")
                                    .map(|(_, v)| v)
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };
                            let decoded = decode_mime_part_raw_bytes_bounded(
                                sec_bytes,
                                &cte,
                                MAX_ATTACHMENT_BYTES_CACHE,
                            )
                            .ok_or_else(|| {
                                AttImapErr::Code(
                                    "too-large",
                                    "This attachment exceeds the 25 MiB download limit or could not be decoded.".into(),
                                )
                            })?;
                            out_items.push(DecodedAttachmentBytes {
                                attachment_id: target.att_id.clone(),
                                filename: target.filename.clone(),
                                mime: target.mime.clone(),
                                data: decoded,
                            });
                            continue;
                        }
                    }
                    need_full_fallback = true;
                }

                if need_full_fallback {
                    let tag = format!("A{next_tag:03}");
                    next_tag += 1;
                    let cmd = format!("{tag} UID FETCH {uid} (UID RFC822.SIZE BODY.PEEK[])\r\n");
                    wr.write_all(cmd.as_bytes()).await.map_err(|_| {
                        AttImapErr::Code("provider_unavailable", "IMAP message fetch failed.".into())
                    })?;
                    wr.flush().await.map_err(|_| {
                        AttImapErr::Code("provider_unavailable", "IMAP message fetch failed.".into())
                    })?;
                    let (f_ok, items) = read_imap_fetch_items_bounded(
                        &mut reader,
                        &tag,
                        MAX_ATTACHMENT_RAW_RESPONSE_BYTES,
                    )
                    .await
                    .map_err(|m| {
                        if m.contains("exceeded size limit") {
                            AttImapErr::Code(
                                "too-large",
                                "This attachment exceeds the 35 MiB download limit.".into(),
                            )
                        } else {
                            AttImapErr::Code("provider_unavailable", m)
                        }
                    })?;
                    if f_ok {
                        if let Some(raw) = items.into_iter().find(|i| i.uid == uid) {
                            let converted = convert_imap_fetched_row(
                                &account.id,
                                &folder_path,
                                if uid_validity > 0 { uid_validity } else { 1 },
                                effective_now_ms(&overrides),
                                raw,
                            );
                            let mut by_id: HashMap<String, DecodedAttachmentBytes> = converted
                                .decoded_attachments
                                .into_iter()
                                .map(|d| (d.attachment_id.clone(), d))
                                .collect();
                            for target in &missing {
                                if out_items.iter().any(|o| o.attachment_id == target.att_id) {
                                    continue;
                                }
                                if let Some(found) = by_id
                                    .remove(&target.att_id)
                                    .or_else(|| by_id.remove(&target.part_id))
                                    .or_else(|| {
                                        let by_name = by_id
                                            .values()
                                            .find(|d| {
                                                d.filename == target.filename
                                                    && (target.size <= 0
                                                        || d.data.len() as i64 <= target.size * 2 + 64)
                                            })
                                            .map(|d| d.attachment_id.clone());
                                        by_name.and_then(|k| by_id.remove(&k))
                                    })
                                {
                                    out_items.push(DecodedAttachmentBytes {
                                        attachment_id: target.att_id.clone(),
                                        filename: target.filename.clone(),
                                        mime: target.mime.clone(),
                                        data: found.data,
                                    });
                                }
                            }
                        }
                    }
                }
                let logout_tag = format!("A{next_tag:03}");
                let _ = wr
                    .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                    .await;
                let _ = wr.flush().await;
                Ok(out_items)
            });

            match res {
                Ok(items) => {
                    fetched_items = items;
                    break;
                }
                Err(AttImapErr::Auth(_)) if retry.on_login_rejected(can_renew) => {
                    let failed_tok = used_oauth_token.as_deref().unwrap_or("");
                    let db = open_mail_db(host.profile_dir())?;
                    force_imap_oauth_retry_with_db(host, &db, &account, failed_tok, &overrides)
                        .map_err(|e| fail(e.code, &e.message))?;
                }
                Err(AttImapErr::Auth(_)) if account.auth_kind == "oauth2" => {
                    if let Ok(db) = open_mail_db(host.profile_dir()) {
                        set_auth_error(&db, &account.id, Some(REAUTH_PROMPT));
                    }
                    return Err(fail("needs_auth", REAUTH_PROMPT));
                }
                Err(AttImapErr::Auth(m)) => return Err(fail("auth", &m)),
                Err(AttImapErr::Code(code, m)) => return Err(fail(code, &m)),
            }
        }
    }

    if !fetched_items.is_empty() {
        let db = open_mail_db(host.profile_dir())?;
        upsert_attachment_bytes_batch(&db, account_id, email_id, &fetched_items);
    }
    Ok(())
}

pub fn fetch_raw_message_for_unsubscribe(
    host: &mut dyn SpokeHost,
    account_id: &str,
    email_id: &str,
) -> Result<Vec<u8>, Value> {
    if !is_online() {
        return Err(fail(
            "offline",
            "Message source verification requires an internet connection.",
        ));
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let (account, folder_path, uid, uid_validity, gmail_id_opt, draft_pending) = {
        let db = open_mail_db(host.profile_dir())?;
        let Some(account) = account_by_id(&db, account_id) else {
            return Err(fail("not-found", "Mailbox account is unavailable."));
        };
        if !table_exists(&db, "messages") {
            return Err(fail(
                "email-gone",
                "That message is no longer in this mailbox.",
            ));
        }
        let mcols = table_columns(&db, "messages");
        let gid_expr = if mcols.contains("gmail_id") {
            "gmail_id"
        } else {
            "NULL"
        };
        let pending_expr = if mcols.contains("draft_pending") {
            "COALESCE(draft_pending, 0)"
        } else {
            "0"
        };
        let row = db
            .query_row(
                &format!(
                    "SELECT COALESCE(folder_path, ''), COALESCE(uid, 0), COALESCE(uid_validity, 0), {gid_expr}, {pending_expr}
                     FROM messages WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2 LIMIT 1"
                ),
                params![email_id, account_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, i64>(4)? != 0,
                    ))
                },
            )
            .optional()
            .map_err(|_| fail("mail_db", "Message lookup failed."))?
            .ok_or_else(|| fail("email-gone", "That message is no longer in this mailbox."))?;
        (account, row.0, row.1, row.2, row.3, row.4)
    };
    if draft_pending {
        return Err(fail("invalid", "Draft messages cannot be unsubscribed."));
    }
    if account.mail_transport == "gmail_api" {
        let gid = gmail_id_opt
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| fail("not-found", "Message provider ID is unavailable."))?;
        let (key, blob_opt) = select_secret_key(host, &account, "imap", cid);
        let mut blob = blob_opt.ok_or_else(|| fail("needs_auth", REAUTH_PROMPT))?;
        let is_loopback = overrides
            .gmail_port
            .or(overrides.api_port)
            .or(overrides.token_port)
            .is_some();
        let session = HttpSession::new(Duration::from_secs(20), Policy::none(), !is_loopback)
            .map_err(|_| fail("sync", "HTTP client error."))?;
        {
            let db = open_mail_db(host.profile_dir())?;
            blob = ensure_fresh_oauth_token_with_session(
                host,
                &db,
                &account,
                &key,
                &blob,
                &overrides,
                Some(&session),
            )?;
        }
        let base = if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
            format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        } else {
            "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
        };
        let mut refreshed_401 = false;
        let max_json_raw = 48 * 1024 * 1024;
        let detail_opt = {
            let db = open_mail_db(host.profile_dir())?;
            fetch_gmail_message_detail_with_retry(
                host,
                &db,
                &account,
                &key,
                &mut blob,
                &overrides,
                &session,
                &mut refreshed_401,
                &base,
                &gid,
                "raw",
                None,
                max_json_raw,
                is_loopback,
            )
            .map_err(|e| fail(e.code, &e.message))?
        };
        let detail = detail_opt
            .ok_or_else(|| fail("email-gone", "That message is no longer on the server."))?;
        let raw_encoded = detail["raw"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| fail("download_failed", "Original message bytes were missing."))?;
        let raw_bytes = decode_gmail_base64url(raw_encoded)
            .ok_or_else(|| fail("download_failed", "Could not decode original message."))?;
        if raw_bytes.len() > MAX_ATTACHMENT_RAW_RESPONSE_BYTES {
            return Err(fail(
                "source-limit",
                "Message exceeded 35 MiB verification limit.",
            ));
        }
        return Ok(raw_bytes);
    }

    if uid <= 0 || folder_path.trim().is_empty() || has_imap_control_chars(&folder_path) {
        return Err(fail("not-found", "IMAP message location is unavailable."));
    }
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let mut retry = ImapLoginRetry::default();
    loop {
        let (auth_cmd, used_oauth_token) = {
            let db = open_mail_db(host.profile_dir())?;
            imap_auth_command(host, &db, &account, &overrides)
                .map_err(|e| fail(e.code, &e.message))?
        };
        let can_renew = used_oauth_token.is_some();
        let rt = tokio_rt().map_err(|_| fail("sync", "Runtime error."))?;
        enum RawImapErr {
            Auth(String),
            Code(&'static str, String),
        }
        let max_resp = MAX_UNSUB_RAW_MIME_BYTES + 65_536;
        let res = rt.block_on(async {
            let (mut reader, mut wr, _caps) = connect_imap_stream(
                &account.imap_host,
                port,
                account.imap_port,
                account.imap_tls,
                is_loopback,
            )
            .await
            .map_err(|m| RawImapErr::Code("provider_unavailable", m))?;
            authenticate_imap_session(&mut reader, &mut wr, &auth_cmd)
                .await
                .map_err(|(_, m)| RawImapErr::Auth(m))?;
            let select_cmd = format!("A002 SELECT \"{}\"\r\n", escape_imap_quoted(&folder_path));
            wr.write_all(select_cmd.as_bytes()).await.map_err(|_| {
                RawImapErr::Code("provider_unavailable", "IMAP SELECT failed.".into())
            })?;
            wr.flush().await.map_err(|_| {
                RawImapErr::Code("provider_unavailable", "IMAP SELECT failed.".into())
            })?;
            let (select_ok, _, select_lines) = read_imap_tagged_bounded(&mut reader, "A002")
                .await
                .map_err(|m| RawImapErr::Code("provider_unavailable", m))?;
            if !select_ok {
                let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
                let _ = wr.flush().await;
                return Err(RawImapErr::Code("email-gone", "Folder missing.".into()));
            }
            if uid_validity > 0 {
                if let Some(srv_uv) = extract_imap_uidvalidity(&select_lines) {
                    if srv_uv != uid_validity {
                        let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
                        let _ = wr.flush().await;
                        return Err(RawImapErr::Code(
                            "message_changed",
                            "Mailbox UIDVALIDITY changed; refresh the folder.".into(),
                        ));
                    }
                }
            }
            let fetch_cmd = format!("A003 UID FETCH {uid} (UID RFC822.SIZE BODY.PEEK[])\r\n");
            wr.write_all(fetch_cmd.as_bytes()).await.map_err(|_| {
                RawImapErr::Code("provider_unavailable", "IMAP UID FETCH failed.".into())
            })?;
            wr.flush().await.map_err(|_| {
                RawImapErr::Code("provider_unavailable", "IMAP UID FETCH failed.".into())
            })?;
            let (f_ok, items) = read_imap_fetch_items_bounded(&mut reader, "A003", max_resp)
                .await
                .map_err(|m| RawImapErr::Code("provider_unavailable", m))?;
            let _ = wr.write_all(b"A004 LOGOUT\r\n").await;
            let _ = wr.flush().await;
            if !f_ok {
                return Err(RawImapErr::Code(
                    "download_failed",
                    "IMAP fetch failed.".into(),
                ));
            }
            let item = items
                .into_iter()
                .find(|i| i.uid == uid)
                .ok_or_else(|| RawImapErr::Code("email-gone", "Message missing.".into()))?;
            if item.full_bytes.len() > MAX_UNSUB_RAW_MIME_BYTES {
                return Err(RawImapErr::Code(
                    "source-limit",
                    "Message exceeds 64 MiB limit.".into(),
                ));
            }
            Ok(item.full_bytes)
        });
        match res {
            Ok(bytes) => return Ok(bytes),
            Err(RawImapErr::Auth(_)) if retry.on_login_rejected(can_renew) => {
                let failed_tok = used_oauth_token.as_deref().unwrap_or("");
                let db = open_mail_db(host.profile_dir())?;
                force_imap_oauth_retry_with_db(host, &db, &account, failed_tok, &overrides)
                    .map_err(|e| fail(e.code, &e.message))?;
            }
            Err(RawImapErr::Auth(_)) if account.auth_kind == "oauth2" => {
                if let Ok(db) = open_mail_db(host.profile_dir()) {
                    set_auth_error(&db, &account.id, Some(REAUTH_PROMPT));
                }
                return Err(fail("needs_auth", REAUTH_PROMPT));
            }
            Err(RawImapErr::Auth(m)) => return Err(fail("auth", &m)),
            Err(RawImapErr::Code(c, m)) => return Err(fail(c, &m)),
        }
    }
}

fn parse_draft_appenduid(tagged: &str, lines: &[String]) -> Option<(i64, i64)> {
    for line in std::iter::once(tagged).chain(lines.iter().map(String::as_str)) {
        let upper = line.to_ascii_uppercase();
        if let Some(idx) = upper.find("[APPENDUID ") {
            let rest = &upper[idx + "[APPENDUID ".len()..];
            let end = rest.find(']')?;
            let mut parts = rest[..end].split_whitespace();
            let uv = parts.next()?.parse::<i64>().ok()?;
            let uid = parts.next()?.parse::<i64>().ok()?;
            if uv > 0 && uid > 0 {
                return Some((uv, uid));
            }
        }
    }
    None
}

fn draft_recipients_from_json(raw: &str) -> Vec<OutgoingRecipient> {
    let val: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let text = match item {
            Value::String(s) => s.trim().to_owned(),
            Value::Object(map) => {
                let addr = map
                    .get("address")
                    .or_else(|| map.get("email"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let name = map.get("name").and_then(Value::as_str).unwrap_or("").trim();
                if addr.is_empty() {
                    continue;
                }
                if name.is_empty() {
                    addr.to_owned()
                } else {
                    format!("{name} <{addr}>")
                }
            }
            _ => continue,
        };
        if let Ok(parsed) =
            parse_outgoing_recipients(&Value::Array(vec![Value::String(text)]), "Recipient")
        {
            out.extend(parsed);
        }
    }
    out
}

pub fn sync_saved_draft_remote(
    host: &mut dyn SpokeHost,
    account_id: &str,
    email_id: &str,
) -> Result<(), String> {
    if !is_online() {
        return Err("offline".to_owned());
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());

    struct DraftRow {
        account: AccountRecord,
        folder_path: String,
        thread_id: String,
        rfc_message_id: String,
        in_reply_to: Option<String>,
        subject: String,
        from_addr: String,
        from_display_name: String,
        to_json: String,
        cc_json: String,
        recipient_headers_json: String,
        text_body: String,
        html_body: String,
        attachments_json: String,
        drafts_folder_path: String,
    }

    let (row, attachments) = {
        let db = open_mail_db(host.profile_dir()).map_err(|_| "db unavailable".to_owned())?;
        let Some(account) = account_by_id(&db, account_id) else {
            return Err("account unavailable".to_owned());
        };
        if !table_exists(&db, "messages") {
            return Err("messages table missing".to_owned());
        }
        let mcols = table_columns(&db, "messages");
        let col_or = |c: &str, fallback: &str| {
            if mcols.contains(c) {
                format!("COALESCE({c}, {fallback})")
            } else {
                fallback.to_owned()
            }
        };
        let sql = format!(
            "SELECT COALESCE(folder_path, 'Drafts'), COALESCE(thread_id, ''), COALESCE(rfc_message_id, ''),
                    {in_reply_to}, COALESCE(subject, ''), COALESCE(from_addr, ''), {from_name},
                    COALESCE(to_json, '[]'), {cc_json}, {rh_json}, {text_body}, {html_body}, {atts}, COALESCE(is_draft, 0)
             FROM messages WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2 LIMIT 1",
            in_reply_to = col_or("in_reply_to", "''"),
            from_name = col_or("from_display_name", "''"),
            cc_json = col_or("cc_json", "'[]'"),
            rh_json = col_or("recipient_headers_json", "'{}'"),
            text_body = col_or("text_body", "''"),
            html_body = col_or("html_body", "''"),
            atts = col_or("attachments_json", "'[]'"),
        );
        let fetched = db
            .query_row(&sql, params![email_id, account_id], |r| {
                let is_draft: i64 = r.get(13)?;
                let irt: String = r.get(3)?;
                Ok((
                    is_draft != 0,
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    (!irt.trim().is_empty()).then_some(irt),
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, String>(12)?,
                ))
            })
            .optional()
            .map_err(|_| "draft lookup failed".to_owned())?
            .ok_or_else(|| "draft missing".to_owned())?;
        if !fetched.0 {
            return Err("message is not a draft".to_owned());
        }
        let drafts_folder_path = if table_exists(&db, "folders") {
            db.query_row(
                "SELECT path FROM folders WHERE account_id = ?1 AND LOWER(TRIM(COALESCE(well_known, ''))) = 'drafts' LIMIT 1",
                [account_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if fetched.1.trim().is_empty() {
                    "Drafts".to_owned()
                } else {
                    fetched.1.clone()
                }
            })
        } else {
            fetched.1.clone()
        };
        let att_val: Value = serde_json::from_str(&fetched.13).unwrap_or_else(|_| json!([]));
        let loaded_atts = resolve_outgoing_attachments(&db, &att_val).unwrap_or_default();
        (
            DraftRow {
                account,
                folder_path: fetched.1,
                thread_id: fetched.2,
                rfc_message_id: fetched.3,
                in_reply_to: fetched.4,
                subject: fetched.5,
                from_addr: fetched.6,
                from_display_name: fetched.7,
                to_json: fetched.8,
                cc_json: fetched.9,
                recipient_headers_json: fetched.10,
                text_body: fetched.11,
                html_body: fetched.12,
                attachments_json: fetched.13,
                drafts_folder_path,
            },
            loaded_atts,
        )
    };

    let _ = &row.attachments_json;
    let from_email = {
        let bare = bare_address(&row.from_addr);
        if bare.is_empty() {
            row.account.email.clone()
        } else {
            bare
        }
    };
    let to_recipients = draft_recipients_from_json(&row.to_json);
    let cc_recipients = draft_recipients_from_json(&row.cc_json);
    let refs_val: Value = serde_json::from_str(&row.recipient_headers_json).unwrap_or(Value::Null);
    let refs_str = refs_val["references"].as_array().map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    });
    let message_id = if row.rfc_message_id.trim().is_empty() {
        format!("<draft-{}@morrow.local>", random_hex(12))
    } else {
        row.rfc_message_id.clone()
    };
    let raw_rfc5322 = build_outgoing_rfc5322_message(
        &from_email,
        &row.from_display_name,
        &to_recipients,
        &cc_recipients,
        &row.subject,
        &message_id,
        row.in_reply_to.as_deref(),
        refs_str.as_deref().filter(|s| !s.is_empty()),
        &row.text_body,
        &row.html_body,
        &attachments,
    );

    if row.account.mail_transport == "gmail_api" {
        let (key, blob_opt) = select_secret_key(host, &row.account, "imap", cid);
        let mut blob = blob_opt.ok_or_else(|| "missing oauth grant".to_owned())?;
        let is_loopback = overrides
            .gmail_port
            .or(overrides.api_port)
            .or(overrides.token_port)
            .is_some();
        let session = HttpSession::new(Duration::from_secs(20), Policy::none(), !is_loopback)
            .map_err(|_| "http client error".to_owned())?;
        {
            let db = open_mail_db(host.profile_dir()).map_err(|_| "db unavailable".to_owned())?;
            blob = ensure_fresh_oauth_token_with_session(
                host,
                &db,
                &row.account,
                &key,
                &blob,
                &overrides,
                Some(&session),
            )
            .map_err(|_| "oauth refresh failed".to_owned())?;
        }
        let base = if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
            format!("http://127.0.0.1:{port}/gmail/v1/users/me")
        } else {
            "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
        };
        let encoded = URL_SAFE_NO_PAD.encode(raw_rfc5322.as_bytes());
        let mut msg_obj = json!({ "raw": encoded });
        let tid = row.thread_id.trim();
        if !tid.is_empty()
            && tid != email_id
            && !tid.starts_with("m-draft-")
            && tid.bytes().all(|b| b.is_ascii_hexdigit())
        {
            msg_obj["threadId"] = json!(tid);
        }
        let body_str = json!({ "message": msg_obj }).to_string();
        let url = format!("{base}/drafts");
        let resp = session.block_on(async {
            session
                .client()
                .post(&url)
                .bearer_auth(&blob.access_token)
                .header("content-type", "application/json")
                .body(body_str)
                .send()
                .await
        });
        let r = resp.map_err(|_| "gmail draft post failed".to_owned())?;
        if !r.status().is_success() {
            return Err(format!("gmail draft rejected HTTP {}", r.status().as_u16()));
        }
        let txt = session
            .block_on(read_bounded_text(r, MAX_HTTP_BODY_BYTES))
            .unwrap_or_default();
        let parsed: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
        let remote_msg_id = parsed["message"]["id"]
            .as_str()
            .or_else(|| parsed["id"].as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if remote_msg_id.is_empty() {
            return Err("gmail draft missing id".to_owned());
        }
        let db = open_mail_db(host.profile_dir()).map_err(|_| "db unavailable".to_owned())?;
        let mcols = table_columns(&db, "messages");
        if mcols.contains("draft_pending") && mcols.contains("gmail_id") {
            let _ = db.execute(
                "UPDATE messages SET draft_pending = 0, gmail_id = ?1 WHERE id COLLATE BINARY = ?2 AND account_id COLLATE BINARY = ?3 AND COALESCE(is_draft, 0) = 1",
                params![remote_msg_id, email_id, account_id],
            );
        } else if mcols.contains("draft_pending") {
            let _ = db.execute(
                "UPDATE messages SET draft_pending = 0 WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2 AND COALESCE(is_draft, 0) = 1",
                params![email_id, account_id],
            );
        }
        return Ok(());
    }

    if row.account.imap_host.trim().is_empty() && overrides.imap_port.is_none() {
        return Err("missing imap host".to_owned());
    }
    let target_folder = if row.drafts_folder_path.trim().is_empty() {
        row.folder_path.as_str()
    } else {
        row.drafts_folder_path.as_str()
    };
    if has_imap_control_chars(target_folder) {
        return Err("invalid drafts folder".to_owned());
    }
    let is_loopback = overrides.imap_port.is_some() || row.account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(row.account.imap_port);
    let mut retry = ImapLoginRetry::default();
    let append_uid = loop {
        let (auth_cmd, used_oauth_token) = {
            let db = open_mail_db(host.profile_dir()).map_err(|_| "db unavailable".to_owned())?;
            imap_auth_command(host, &db, &row.account, &overrides).map_err(|e| e.message)?
        };
        let can_renew = used_oauth_token.is_some();
        let rt = tokio_rt().map_err(|_| "runtime error".to_owned())?;
        enum AppendErr {
            Auth(String),
            Other(String),
        }
        let raw_bytes = raw_rfc5322.as_bytes();
        let escaped_folder = escape_imap_quoted(target_folder);
        let res = rt.block_on(async {
            let (mut reader, mut wr, _caps) = connect_imap_stream(
                &row.account.imap_host,
                port,
                row.account.imap_port,
                row.account.imap_tls,
                is_loopback,
            )
            .await
            .map_err(AppendErr::Other)?;
            authenticate_imap_session(&mut reader, &mut wr, &auth_cmd)
                .await
                .map_err(|(_, m)| AppendErr::Auth(m))?;
            let header = format!(
                "A002 APPEND \"{}\" (\\Draft \\Seen) {{{}}}\r\n",
                escaped_folder,
                raw_bytes.len()
            );
            wr.write_all(header.as_bytes())
                .await
                .map_err(|_| AppendErr::Other("IMAP APPEND header write failed".into()))?;
            wr.flush()
                .await
                .map_err(|_| AppendErr::Other("IMAP APPEND header flush failed".into()))?;
            let mut cont_buf = Vec::new();
            let got = read_bounded_line_bytes_timeout(
                &mut reader,
                &mut cont_buf,
                Duration::from_secs(10),
                MAX_IMAP_PROTOCOL_LINE_BYTES,
                "IMAP APPEND continuation timeout",
                "IMAP APPEND continuation failed",
                "IMAP APPEND continuation exceeded size limit",
            )
            .await
            .map_err(AppendErr::Other)?;
            if !got || !cont_buf.starts_with(b"+") {
                let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
                let _ = wr.flush().await;
                return Err(AppendErr::Other(
                    "IMAP server rejected APPEND continuation".into(),
                ));
            }
            wr.write_all(raw_bytes)
                .await
                .map_err(|_| AppendErr::Other("IMAP APPEND body write failed".into()))?;
            wr.write_all(b"\r\n")
                .await
                .map_err(|_| AppendErr::Other("IMAP APPEND crlf failed".into()))?;
            wr.flush()
                .await
                .map_err(|_| AppendErr::Other("IMAP APPEND body flush failed".into()))?;
            let (ok, tagged, lines) = read_imap_tagged_bounded(&mut reader, "A002")
                .await
                .map_err(AppendErr::Other)?;
            let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
            let _ = wr.flush().await;
            if !ok {
                return Err(AppendErr::Other(format!("IMAP APPEND failed: {tagged}")));
            }
            Ok(parse_draft_appenduid(&tagged, &lines))
        });
        match res {
            Ok(au) => break au,
            Err(AppendErr::Auth(_)) if retry.on_login_rejected(can_renew) => {
                let failed_tok = used_oauth_token.as_deref().unwrap_or("");
                let db =
                    open_mail_db(host.profile_dir()).map_err(|_| "db unavailable".to_owned())?;
                force_imap_oauth_retry_with_db(host, &db, &row.account, failed_tok, &overrides)
                    .map_err(|e| e.message)?;
            }
            Err(AppendErr::Auth(m)) => return Err(m),
            Err(AppendErr::Other(m)) => return Err(m),
        }
    };

    let db = open_mail_db(host.profile_dir()).map_err(|_| "db unavailable".to_owned())?;
    let mcols = table_columns(&db, "messages");
    if mcols.contains("draft_pending") {
        if let Some((uv, new_uid)) = append_uid {
            let _ = db.execute(
                "UPDATE messages SET draft_pending = 0, uid = ?1, uid_validity = ?2 WHERE id COLLATE BINARY = ?3 AND account_id COLLATE BINARY = ?4 AND COALESCE(is_draft, 0) = 1",
                params![new_uid, uv, email_id, account_id],
            );
        } else {
            let _ = db.execute(
                "UPDATE messages SET draft_pending = 0 WHERE id COLLATE BINARY = ?1 AND account_id COLLATE BINARY = ?2 AND COALESCE(is_draft, 0) = 1",
                params![email_id, account_id],
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ImapMoveStep {
    from: String,
    to: String,
    name: String,
}

struct ImapMovePlan {
    source: String,
    next: String,
    renames: Vec<ImapMoveStep>,
}

fn plan_imap_move(
    folders: &[crate::storage::FolderRecord],
    source_path: &str,
    dest_parent: &str,
    sep: &str,
) -> Result<ImapMovePlan, Value> {
    let Some(row) = folders.iter().find(|f| f.path == source_path) else {
        return Err(fail("not-found", "That folder is not in this mailbox."));
    };
    if row.well_known.as_deref().is_some_and(|w| !w.is_empty())
        || source_path.eq_ignore_ascii_case("INBOX")
    {
        return Err(fail("invalid", "This folder cannot be moved."));
    }
    let child_prefix = format!("{source_path}{sep}");
    if dest_parent == source_path
        || (!dest_parent.is_empty() && dest_parent.starts_with(&child_prefix))
    {
        return Err(fail(
            "invalid",
            "A folder cannot move into itself or one of its own sub-folders.",
        ));
    }
    if !dest_parent.is_empty() {
        let Some(dest_row) = folders.iter().find(|f| f.path == dest_parent) else {
            return Err(fail("not-found", "Destination folder was not found."));
        };
        if dest_row
            .well_known
            .as_deref()
            .is_some_and(|w| !w.is_empty())
            || dest_parent.eq_ignore_ascii_case("INBOX")
        {
            return Err(fail("unsupported", "Move into a user folder or top level."));
        }
    }

    let known: HashSet<&str> = folders.iter().map(|r| r.path.as_str()).collect();
    let mut current_parent = "";
    let mut cursor = source_path;
    while let Some(cut) = cursor.rfind(sep) {
        if cut == 0 {
            break;
        }
        let maybe = &cursor[..cut];
        if known.contains(maybe) {
            current_parent = maybe;
            break;
        }
        cursor = maybe;
    }
    if dest_parent == current_parent {
        return Err(fail("invalid", "This folder is already there."));
    }
    let leaf = match source_path.rfind(sep) {
        Some(pos) => &source_path[pos + sep.len()..],
        None => source_path,
    };
    if leaf.is_empty() {
        return Err(fail("invalid", "That folder name cannot be moved."));
    }
    let next = if dest_parent.is_empty() {
        leaf.to_owned()
    } else {
        format!("{dest_parent}{sep}{leaf}")
    };
    let mut moving: Vec<&crate::storage::FolderRecord> = folders
        .iter()
        .filter(|r| r.path == source_path || r.path.starts_with(&child_prefix))
        .collect();
    moving.sort_by_key(|r| r.path.len());
    let moving_paths: HashSet<&str> = moving.iter().map(|r| r.path.as_str()).collect();
    let mut renames = Vec::with_capacity(moving.len());
    let mut used = HashSet::new();
    for item in moving {
        let suffix = &item.path[source_path.len()..];
        let to = format!("{next}{suffix}");
        if folders
            .iter()
            .any(|r| r.path == to && !moving_paths.contains(r.path.as_str()))
            || !used.insert(to.clone())
        {
            return Err(fail(
                "collision",
                &format!("“{to}” already exists, so this move was not started."),
            ));
        }
        let name = to
            .rfind(sep)
            .map_or(to.as_str(), |idx| &to[idx + sep.len()..])
            .to_owned();
        renames.push(ImapMoveStep {
            from: item.path.clone(),
            to,
            name,
        });
    }
    Ok(ImapMovePlan {
        source: source_path.to_owned(),
        next,
        renames,
    })
}

fn imap_auth_command_from_host(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    overrides: &TestLoopbackEndpoints,
) -> Result<(String, Option<String>), String> {
    let db = open_mail_db(host.profile_dir())
        .map_err(|_| "Mailbox database is unavailable.".to_owned())?;
    imap_auth_command(host, &db, account, overrides).map_err(|e| e.message)
}

fn imap_create_and_verify(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    target_path: &str,
) -> Result<(), String> {
    if has_imap_control_chars(target_path) {
        return Err("Folder path contains unsupported control characters.".to_owned());
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let mut retry = ImapLoginRetry::default();

    loop {
        let (auth_cmd, used_oauth_token) = imap_auth_command_from_host(host, account, &overrides)?;
        let can_renew = used_oauth_token.is_some();
        let rt = tokio_rt().map_err(|_| "Runtime error.".to_owned())?;
        let res = rt.block_on(async {
            let (mut reader, mut wr, _caps) = connect_imap_stream(
                &account.imap_host,
                port,
                account.imap_port,
                account.imap_tls,
                is_loopback,
            )
            .await
            .map_err(|e| ("connect", e))?;
            authenticate_imap_session(&mut reader, &mut wr, &auth_cmd).await?;

            let escaped_target = escape_imap_quoted(target_path);
            let create_cmd = format!("A002 CREATE \"{escaped_target}\"\r\n");
            wr.write_all(create_cmd.as_bytes())
                .await
                .map_err(|_| ("create", "IMAP CREATE failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("create", "IMAP CREATE failed.".to_owned()))?;
            let (create_ok, _, _) = read_imap_tagged_bounded(&mut reader, "A002")
                .await
                .map_err(|e| ("create", e))?;
            if !create_ok {
                return Err(("create", "Mail server rejected folder creation.".to_owned()));
            }

            let list_cmd = format!("A003 LIST \"\" \"{escaped_target}\"\r\n");
            wr.write_all(list_cmd.as_bytes())
                .await
                .map_err(|_| ("list", "IMAP LIST failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("list", "IMAP LIST failed.".to_owned()))?;
            let (list_ok, _, list_lines) = read_imap_tagged_bounded(&mut reader, "A003")
                .await
                .map_err(|e| ("list", e))?;
            let _ = wr.write_all(b"A004 LOGOUT\r\n").await;
            let _ = wr.flush().await;
            if !list_ok {
                return Err((
                    "list",
                    "Could not verify created folder on IMAP server.".to_owned(),
                ));
            }
            let confirmed = list_lines
                .iter()
                .filter_map(|line| parse_imap_list_line(line))
                .any(|(path, _, _)| path == target_path);
            if !confirmed {
                return Err((
                    "list",
                    "The server did not confirm the created folder in LIST.".to_owned(),
                ));
            }
            Ok(())
        });

        match res {
            Ok(()) => return Ok(()),
            Err(("auth", msg)) if retry.on_login_rejected(can_renew) => {
                if !force_imap_oauth_retry(host, account, used_oauth_token.as_deref()) {
                    return Err(msg);
                }
            }
            Err((_, msg)) => return Err(msg),
        }
    }
}

fn imap_rename_and_verify(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    plan: &ImapMovePlan,
) -> Result<HashSet<String>, String> {
    for step in &plan.renames {
        if has_imap_control_chars(&step.from) || has_imap_control_chars(&step.to) {
            return Err("Folder path contains unsupported control characters.".to_owned());
        }
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let mut retry = ImapLoginRetry::default();

    loop {
        let (auth_cmd, used_oauth_token) = imap_auth_command_from_host(host, account, &overrides)?;
        let can_renew = used_oauth_token.is_some();
        let rt = tokio_rt().map_err(|_| "Runtime error.".to_owned())?;
        let res = rt.block_on(async {
            let (mut reader, mut wr, _caps) = connect_imap_stream(
                &account.imap_host,
                port,
                account.imap_port,
                account.imap_tls,
                is_loopback,
            )
            .await
            .map_err(|e| ("connect", e))?;
            authenticate_imap_session(&mut reader, &mut wr, &auth_cmd).await?;

            let mut tag_num = 2usize;
            let rename_cmd = format!(
                "A{tag_num:03} RENAME \"{}\" \"{}\"\r\n",
                escape_imap_quoted(&plan.source),
                escape_imap_quoted(&plan.next)
            );
            let rename_tag = format!("A{tag_num:03}");
            tag_num += 1;
            wr.write_all(rename_cmd.as_bytes())
                .await
                .map_err(|_| ("rename", "IMAP RENAME failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("rename", "IMAP RENAME failed.".to_owned()))?;
            let (rename_ok, _, _) = read_imap_tagged_bounded(&mut reader, &rename_tag)
                .await
                .map_err(|e| ("rename", e))?;
            if !rename_ok {
                return Err((
                    "rename",
                    "Could not rename folder on mail server.".to_owned(),
                ));
            }

            let list_tag = format!("A{tag_num:03}");
            tag_num += 1;
            let list_cmd = format!("{list_tag} LIST \"\" \"*\"\r\n");
            wr.write_all(list_cmd.as_bytes())
                .await
                .map_err(|_| ("list", "IMAP LIST failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("list", "IMAP LIST failed.".to_owned()))?;
            let (list_ok, _, list_lines) = read_imap_tagged_bounded(&mut reader, &list_tag)
                .await
                .map_err(|e| ("list", e))?;
            if !list_ok {
                let _ = wr
                    .write_all(format!("A{tag_num:03} LOGOUT\r\n").as_bytes())
                    .await;
                let _ = wr.flush().await;
                return Err(("list", "Could not verify folders after RENAME.".to_owned()));
            }
            let mut server_paths: HashSet<String> = list_lines
                .iter()
                .filter_map(|line| parse_imap_list_line(line).map(|(p, _, _)| p))
                .collect();

            // Some IMAP servers do not auto-rename inferior folders; rename remaining ones explicitly.
            let mut extra_renames = false;
            for step in plan.renames.iter().skip(1) {
                if server_paths.contains(&step.from) && !server_paths.contains(&step.to) {
                    let ctag = format!("A{tag_num:03}");
                    tag_num += 1;
                    let ccmd = format!(
                        "{ctag} RENAME \"{}\" \"{}\"\r\n",
                        escape_imap_quoted(&step.from),
                        escape_imap_quoted(&step.to)
                    );
                    wr.write_all(ccmd.as_bytes())
                        .await
                        .map_err(|_| ("rename", "IMAP child RENAME failed.".to_owned()))?;
                    wr.flush()
                        .await
                        .map_err(|_| ("rename", "IMAP child RENAME failed.".to_owned()))?;
                    let (cok, _, _) = read_imap_tagged_bounded(&mut reader, &ctag)
                        .await
                        .map_err(|e| ("rename", e))?;
                    if cok {
                        extra_renames = true;
                    }
                }
            }
            if extra_renames {
                let ltag = format!("A{tag_num:03}");
                tag_num += 1;
                wr.write_all(format!("{ltag} LIST \"\" \"*\"\r\n").as_bytes())
                    .await
                    .map_err(|_| ("list", "IMAP LIST failed.".to_owned()))?;
                wr.flush()
                    .await
                    .map_err(|_| ("list", "IMAP LIST failed.".to_owned()))?;
                if let Ok((true, _, lines2)) = read_imap_tagged_bounded(&mut reader, &ltag).await {
                    server_paths = lines2
                        .iter()
                        .filter_map(|line| parse_imap_list_line(line).map(|(p, _, _)| p))
                        .collect();
                }
            }

            let _ = wr
                .write_all(format!("A{tag_num:03} LOGOUT\r\n").as_bytes())
                .await;
            let _ = wr.flush().await;
            Ok(server_paths)
        });

        match res {
            Ok(server_paths) => return Ok(server_paths),
            Err(("auth", msg)) if retry.on_login_rejected(can_renew) => {
                if !force_imap_oauth_retry(host, account, used_oauth_token.as_deref()) {
                    return Err(msg);
                }
            }
            Err((_, msg)) => return Err(msg),
        }
    }
}

pub fn folder_management_imap(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    if let Err(err) = check_folder_recovery_safe(host.profile_dir()) {
        return err;
    }
    let account_id = payload["accountId"].as_str().unwrap_or("").trim();
    if account_id.is_empty() {
        return fail("account_removed", "That mailbox is no longer connected.");
    }
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(account) = account_by_id(&db, account_id) else {
        return fail("account_removed", "That mailbox is no longer connected.");
    };
    let Some(expected_epoch) = payload["expectedEpoch"].as_i64() else {
        return fail("account_removed", "That mailbox is no longer connected.");
    };
    if expected_epoch != account.gmail_generation.unwrap_or(0) {
        return fail(
            "account_removed",
            "That mailbox connection changed. Refresh and review again.",
        );
    }
    let action = payload["action"].as_str().unwrap_or("");
    let profile_dir = host
        .profile_dir()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let delimiter = if account.delimiter.is_empty() {
        "/"
    } else {
        account.delimiter.as_str()
    };

    match action {
        "cancelReview" => {
            if let Some(review_id) = payload["reviewId"].as_str() {
                if let Ok(mut store) = IMAP_FOLDER_REVIEWS.lock() {
                    store.remove(&(profile_dir, review_id.to_owned()));
                }
            }
            ok(Value::Bool(true))
        }
        "review" => {
            let intent = payload["intent"].as_str().unwrap_or("delete");
            if intent != "create" {
                return fail(
                    "unsupported",
                    "Folder deletion is unavailable until moving the folder and its mail to Trash and restoring the same folder can be verified for this server. No irreversible delete is available.",
                );
            }
            let folders = folders_for(&db, &account.id);
            let parent_id_opt = payload["folderId"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (parent_path, parent_name) = if let Some(pid) = parent_id_opt {
                if has_imap_control_chars(pid) {
                    return fail(
                        "invalid",
                        "Folder path contains unsupported control characters.",
                    );
                }
                let Some(row) = folders.iter().find(|f| f.path == pid) else {
                    return fail("conflict", "That folder is no longer in this mailbox.");
                };
                let display = if row.name.is_empty() {
                    row.path.clone()
                } else {
                    row.name.clone()
                };
                (row.path.clone(), display)
            } else {
                (String::new(), "Top level".to_owned())
            };
            let review_id = format!("frev-{}-{}", now_ms(), random_hex(4));
            let now_secs = u64::try_from((now_ms().max(0)) / 1000).unwrap_or(0);
            if let Ok(mut store) = IMAP_FOLDER_REVIEWS.lock() {
                store.insert(
                    (profile_dir, review_id.clone()),
                    ImapFolderReview {
                        account_id: account.id.clone(),
                        parent_path: parent_path.clone(),
                        expected_epoch,
                        created_at_secs: now_secs,
                    },
                );
            }
            ok(json!({
                "reviewId": review_id,
                "accountId": account.id,
                "mailbox": account.email,
                "intent": "create",
                "folderId": if parent_path.is_empty() { Value::Null } else { json!(parent_path) },
                "name": "",
                "parentName": parent_name,
                "disclosure": "",
                "graceMs": 0,
            }))
        }
        "create" => {
            if account.mail_transport == "gmail_api"
                || (account.profile.eq_ignore_ascii_case("gmail") && account.auth_kind == "oauth2")
            {
                return fail(
                    "unsupported",
                    "Use Gmail label creation for Gmail OAuth accounts.",
                );
            }
            let reviewed_parent = if let Some(review_id) = payload["reviewId"].as_str() {
                let ticket = IMAP_FOLDER_REVIEWS
                    .lock()
                    .ok()
                    .and_then(|mut store| store.remove(&(profile_dir, review_id.to_owned())));
                let Some(ticket) = ticket else {
                    return fail("conflict", "Folder review expired or already used.");
                };
                let now_secs = u64::try_from((now_ms().max(0)) / 1000).unwrap_or(0);
                if now_secs.saturating_sub(ticket.created_at_secs) > FOLDER_REVIEW_TTL_SECS
                    || ticket.account_id != account.id
                    || ticket.expected_epoch != expected_epoch
                {
                    return fail(
                        "conflict",
                        "This mailbox or folder changed. Review the action again.",
                    );
                }
                (!ticket.parent_path.is_empty()).then_some(ticket.parent_path)
            } else {
                payload["parentId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };

            let Some(raw_name) = payload["name"].as_str() else {
                return fail("unsupported", "Enter a folder name.");
            };
            let leaf_name = match validate_imap_folder_name(raw_name, delimiter) {
                Ok(n) => n,
                Err(code) => return fail(code, "That folder name conflicts or is unsupported."),
            };
            let folders = folders_for(&db, &account.id);
            let target_path = if let Some(ref parent_path) = reviewed_parent {
                if has_imap_control_chars(parent_path) {
                    return fail(
                        "invalid",
                        "Parent folder path contains unsupported characters.",
                    );
                }
                if !folders.iter().any(|f| f.path == *parent_path) {
                    return fail("conflict", "Parent folder is no longer in this mailbox.");
                }
                format!("{parent_path}{delimiter}{leaf_name}")
            } else {
                leaf_name.clone()
            };
            if target_path.encode_utf16().count() > 4096
                || folders
                    .iter()
                    .any(|f| f.path.eq_ignore_ascii_case(&target_path))
            {
                return fail("conflict", "That folder name conflicts or is unsupported.");
            }
            if !is_online() {
                return fail(
                    "offline",
                    "Reconnect to the network before creating a folder.",
                );
            }
            let account_clone = account.clone();
            drop(db);

            if let Err(err_msg) = imap_create_and_verify(host, &account_clone, &target_path) {
                return fail("PROVIDER_ERROR", &err_msg);
            }
            let db = match open_mail_db(host.profile_dir()) {
                Ok(c) => c,
                Err(err) => return err,
            };
            if table_exists(&db, "folders") {
                let fcols = table_columns(&db, "folders");
                let updated = db
                    .execute(
                        "UPDATE folders SET name = ?1 WHERE account_id = ?2 AND path = ?3",
                        params![leaf_name, account_clone.id, target_path],
                    )
                    .unwrap_or(0);
                if updated == 0 {
                    let insert_res = if fcols.contains("provider_id") {
                        db.execute(
                            "INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES (?1, ?2, ?3, NULL, NULL)",
                            params![account_clone.id, target_path, leaf_name],
                        )
                    } else {
                        db.execute(
                            "INSERT INTO folders (account_id, path, name, well_known) VALUES (?1, ?2, ?3, NULL)",
                            params![account_clone.id, target_path, leaf_name],
                        )
                    };
                    if insert_res.is_err() {
                        return fail("mail_db", "Folder cache insert failed.");
                    }
                }
            }
            let views = account_views(&db);
            host.emit_event(
                "mail:accountsUpdated",
                json!({ "source": "server", "accounts": views }),
            );
            host.emit_event(
                "mail:folderManagementChanged",
                json!({ "accountId": account_clone.id }),
            );
            ok(json!({
                "created": true,
                "id": target_path,
                "path": target_path,
                "name": leaf_name,
            }))
        }
        _ => fail(
            "unsupported",
            "That folder-management action is not available.",
        ),
    }
}

pub fn move_imap_folder(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    if let Err(err) = check_folder_recovery_safe(host.profile_dir()) {
        return err;
    }
    let account_id = payload["accountId"].as_str().unwrap_or("").trim();
    if account_id.is_empty() {
        return fail("not-found", "That account is not connected.");
    }
    let source_id = payload["folderId"].as_str().unwrap_or("");
    let dest_parent = payload["destinationId"].as_str().unwrap_or("");
    if source_id.is_empty()
        || has_imap_control_chars(source_id)
        || has_imap_control_chars(dest_parent)
        || source_id.contains(['*', '%'])
        || dest_parent.contains(['*', '%'])
    {
        return fail("invalid", "Folder path contains unsupported characters.");
    }
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let Some(account) = account_by_id(&db, account_id) else {
        return fail("not-found", "That account is not connected.");
    };
    if account.mail_transport == "gmail_api" {
        return fail(
            "unsupported",
            "Use provider folder move for Gmail API accounts.",
        );
    }
    let delimiter = if account.delimiter.is_empty() {
        "/"
    } else {
        account.delimiter.as_str()
    };
    let folders = folders_for(&db, &account.id);
    let plan = match plan_imap_move(&folders, source_id, dest_parent, delimiter) {
        Ok(p) => p,
        Err(err) => return err,
    };
    if !is_online() {
        return fail(
            "offline",
            "Reconnect to the network before moving a folder.",
        );
    }
    let account_clone = account.clone();
    drop(db);

    let server_paths = match imap_rename_and_verify(host, &account_clone, &plan) {
        Ok(paths) => paths,
        Err(err_msg) => return fail("PROVIDER_ERROR", &err_msg),
    };

    let mut db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    if !server_paths.contains(&plan.next) {
        return fail(
            "partial",
            "The server did not show the folder at its new path, so cached mail was left in place.",
        );
    }

    let tx = match db.transaction() {
        Ok(t) => t,
        Err(_) => return fail("mail_db", "Could not start folder move transaction."),
    };
    let has_messages = table_exists(&tx, "messages");
    let mut moved = Vec::new();
    for step in &plan.renames {
        if !server_paths.is_empty() && !server_paths.contains(&step.to) {
            continue;
        }
        let dest_exists: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM folders WHERE account_id = ?1 AND path = ?2",
                params![account_clone.id, step.to],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if dest_exists > 0 {
            return fail(
                "partial",
                "The server renamed the folder, but the local cache already had the new path, so cached mail was left in place.",
            );
        }
        if tx
            .execute(
                "UPDATE folders SET path = ?1, name = ?2 WHERE account_id = ?3 AND path = ?4",
                params![step.to, step.name, account_clone.id, step.from],
            )
            .is_err()
        {
            return fail("mail_db", "Folder cache rewrite failed.");
        }
        if has_messages
            && tx
                .execute(
                    "UPDATE messages SET folder_path = ?1 WHERE account_id = ?2 AND folder_path = ?3",
                    params![step.to, account_clone.id, step.from],
                )
                .is_err()
        {
            return fail("mail_db", "Message folder cache rewrite failed.");
        }
        moved.push(step.clone());
    }
    if !moved.iter().any(|m| m.from == plan.source) {
        return fail(
            "partial",
            "The server did not show the folder at its new path, so cached mail was left in place.",
        );
    }
    if tx.commit().is_err() {
        return fail("mail_db", "Could not commit folder move transaction.");
    }

    let views = account_views(&db);
    host.emit_event(
        "mail:accountsUpdated",
        json!({ "source": "server", "accounts": views }),
    );
    host.emit_event(
        "mail:folderManagementChanged",
        json!({ "accountId": account_clone.id }),
    );
    host.emit_event(
        "mail:emailsUpdated",
        json!({ "accountId": account_clone.id, "folderId": plan.next, "folderIds": Value::Null }),
    );
    ok(json!({
        "id": plan.next,
        "from": plan.source,
        "renames": moved.iter().map(|s| json!({ "from": s.from, "to": s.to })).collect::<Vec<_>>(),
        "warning": "",
    }))
}

fn dot_stuff_smtp_body(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    normalized
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.starts_with('.') {
                format!(".{line}")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

const MAX_OUTGOING_ATTACHMENTS: usize = 25;
const MAX_OUTGOING_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;

struct OutgoingAttachment {
    blob_id: String,
    filename: String,
    mime_type: String,
    content_id: Option<String>,
    data: Vec<u8>,
    sha256: String,
}

fn sanitize_header_text(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !matches!(c, '\r' | '\n' | '\0'))
        .collect()
}

fn encode_rfc2047_if_needed(raw: &str) -> String {
    let clean = sanitize_header_text(raw);
    if clean.is_empty() || clean.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return clean;
    }
    let mut words = Vec::new();
    let mut start = 0usize;
    while start < clean.len() {
        let mut end = (start + 45).min(clean.len());
        while end > start && !clean.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = clean[start..]
                .chars()
                .next()
                .map_or(clean.len(), |c| start + c.len_utf8());
        }
        let b64 = BASE64_STD.encode(&clean.as_bytes()[start..end]);
        words.push(format!("=?UTF-8?B?{b64}?="));
        start = end;
    }
    words.join("\r\n ")
}

fn format_display_mailbox(display_name: &str, addr: &str) -> String {
    let clean_name = sanitize_header_text(display_name).trim().to_owned();
    let clean_addr = sanitize_header_text(addr).trim().to_owned();
    if clean_name.is_empty() {
        clean_addr
    } else if clean_name.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        format!(
            "\"{}\" <{clean_addr}>",
            clean_name.replace('\\', "\\\\").replace('"', "\\\"")
        )
    } else {
        format!("{} <{clean_addr}>", encode_rfc2047_if_needed(&clean_name))
    }
}

fn encode_rfc2231_utf8(raw: &str) -> String {
    let mut out = String::from("UTF-8''");
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            )
        {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn sanitize_attachment_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '/' | '\\'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "attachment".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn ascii_filename_fallback(filename: &str) -> String {
    let mapped: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() && !matches!(c, '"' | '\\' | ';') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim();
    if trimmed.is_empty() {
        "attachment".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_mime_type(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((major, minor)) = trimmed.split_once('/') {
        let valid_part = |part: &str| {
            !part.is_empty()
                && part.len() <= 64
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.' | b'_'))
        };
        if valid_part(major) && valid_part(minor) {
            return format!(
                "{}/{}",
                major.to_ascii_lowercase(),
                minor.to_ascii_lowercase()
            );
        }
    }
    "application/octet-stream".to_owned()
}

fn encode_base64_wrapped(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let encoded = BASE64_STD.encode(bytes);
    encoded
        .as_bytes()
        .chunks(76)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn resolve_outgoing_attachments(
    db: &rusqlite::Connection,
    raw_attachments: &Value,
) -> Result<Vec<OutgoingAttachment>, Value> {
    if raw_attachments.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = raw_attachments.as_array() else {
        return Err(fail("invalid", "Attachments must be a list."));
    };
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if items.len() > MAX_OUTGOING_ATTACHMENTS {
        return Err(fail("invalid", "Attach at most 25 files per message."));
    }
    if !table_exists(db, "blobs") {
        return Err(fail(
            "attachment_missing",
            "Attachment storage is unavailable.",
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    let mut total_bytes = 0usize;
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(fail("invalid", "Each attachment must be an object."));
        };
        let storage_url = obj
            .get("storageUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let Some(blob_id) = storage_url
            .strip_prefix("local:")
            .map(str::trim)
            .filter(|id| !id.is_empty() && !id.chars().any(char::is_control))
        else {
            return Err(fail(
                "invalid",
                "Each attachment must reference local:<blob_id> storage.",
            ));
        };
        let blob_row: Option<(String, String, Vec<u8>)> = db
            .query_row(
                "SELECT filename, mime, data FROM blobs WHERE id = ?1",
                [blob_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((db_filename, db_mime, data)) = blob_row else {
            return Err(fail(
                "attachment_missing",
                "An attachment file could not be found in local storage.",
            ));
        };
        if data.is_empty() {
            return Err(fail("invalid", "An attachment file is empty."));
        }
        total_bytes = total_bytes.saturating_add(data.len());
        if total_bytes > MAX_OUTGOING_ATTACHMENT_BYTES {
            return Err(fail(
                "attachment_limit",
                "Attachments exceed the 25 MiB outgoing limit.",
            ));
        }
        let raw_name = obj
            .get("filename")
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&db_filename);
        let filename = sanitize_attachment_filename(raw_name);
        let raw_mime = obj
            .get("mimeType")
            .or_else(|| obj.get("mime"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&db_mime);
        let mime_type = sanitize_mime_type(raw_mime);
        let content_id = obj
            .get("contentId")
            .and_then(Value::as_str)
            .map(sanitize_header_text)
            .map(|s| s.trim().trim_matches(['<', '>']).to_owned())
            .filter(|s| !s.is_empty());
        let sha256 = sha256_hex(&data);
        out.push(OutgoingAttachment {
            blob_id: blob_id.to_owned(),
            filename,
            mime_type,
            content_id,
            data,
            sha256,
        });
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn build_outgoing_rfc5322_message(
    from_addr: &str,
    from_name: &str,
    to_recipients: &[OutgoingRecipient],
    cc_recipients: &[OutgoingRecipient],
    subject: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    references: Option<&str>,
    plain_body: &str,
    html_body: &str,
    attachments: &[OutgoingAttachment],
) -> String {
    let from_header = format_display_mailbox(from_name, from_addr);
    let subject_header = encode_rfc2047_if_needed(subject);
    let mut rfc_lines = vec![
        format!("From: {from_header}"),
        format!("Message-ID: {message_id}"),
        format!("Subject: {subject_header}"),
        "MIME-Version: 1.0".to_owned(),
    ];
    if !to_recipients.is_empty() {
        let formatted_to: Vec<String> = to_recipients
            .iter()
            .map(|r| format_display_mailbox(&r.display_name, &r.bare_email))
            .collect();
        rfc_lines.push(format!("To: {}", formatted_to.join(", ")));
    }
    if !cc_recipients.is_empty() {
        let formatted_cc: Vec<String> = cc_recipients
            .iter()
            .map(|r| format_display_mailbox(&r.display_name, &r.bare_email))
            .collect();
        rfc_lines.push(format!("Cc: {}", formatted_cc.join(", ")));
    }
    if let Some(in_reply) = in_reply_to {
        rfc_lines.push(format!("In-Reply-To: {}", sanitize_header_text(in_reply)));
    }
    if let Some(refs) = references {
        rfc_lines.push(format!("References: {}", sanitize_header_text(refs)));
    }

    let alt_boundary = format!("----=_MorrowAlt_{}", random_hex(12));
    let mut alt_lines = vec![
        format!("Content-Type: multipart/alternative; boundary=\"{alt_boundary}\""),
        String::new(),
        format!("--{alt_boundary}"),
        "Content-Type: text/plain; charset=utf-8".to_owned(),
        "Content-Transfer-Encoding: base64".to_owned(),
        String::new(),
        encode_base64_wrapped(plain_body.as_bytes()),
        format!("--{alt_boundary}"),
        "Content-Type: text/html; charset=utf-8".to_owned(),
        "Content-Transfer-Encoding: base64".to_owned(),
        String::new(),
        encode_base64_wrapped(html_body.as_bytes()),
        format!("--{alt_boundary}--"),
    ];

    if attachments.is_empty() {
        rfc_lines.append(&mut alt_lines);
    } else {
        let mixed_boundary = format!("----=_MorrowMixed_{}", random_hex(12));
        rfc_lines.push(format!(
            "Content-Type: multipart/mixed; boundary=\"{mixed_boundary}\""
        ));
        rfc_lines.push(String::new());
        rfc_lines.push(format!("--{mixed_boundary}"));
        rfc_lines.append(&mut alt_lines);
        for att in attachments {
            rfc_lines.push(format!("--{mixed_boundary}"));
            let ascii_name = ascii_filename_fallback(&att.filename);
            let is_ascii_name = att.filename.bytes().all(|b| (0x20..=0x7e).contains(&b));
            if is_ascii_name {
                rfc_lines.push(format!(
                    "Content-Type: {}; name=\"{ascii_name}\"",
                    att.mime_type
                ));
            } else {
                rfc_lines.push(format!(
                    "Content-Type: {}; name=\"{}\"",
                    att.mime_type,
                    encode_rfc2047_if_needed(&att.filename)
                ));
            }
            let disp = if att.content_id.is_some() {
                "inline"
            } else {
                "attachment"
            };
            if is_ascii_name {
                rfc_lines.push(format!(
                    "Content-Disposition: {disp}; filename=\"{ascii_name}\""
                ));
            } else {
                rfc_lines.push(format!(
                    "Content-Disposition: {disp}; filename=\"{ascii_name}\"; filename*={}",
                    encode_rfc2231_utf8(&att.filename)
                ));
            }
            if let Some(ref cid) = att.content_id {
                rfc_lines.push(format!("Content-ID: <{cid}>"));
            }
            rfc_lines.push("Content-Transfer-Encoding: base64".to_owned());
            rfc_lines.push(String::new());
            rfc_lines.push(encode_base64_wrapped(&att.data));
        }
        rfc_lines.push(format!("--{mixed_boundary}--"));
    }

    rfc_lines.join("\r\n")
}

pub fn send_mail(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let account_id = payload["accountId"].as_str().unwrap_or("");
    let Some(account) = account_by_id(&db, account_id) else {
        return fail("not-found", "Choose an account before sending.");
    };

    let (from_addr, from_name) = match validate_outgoing_from(
        &account,
        payload["fromAddress"].as_str(),
        payload["fromDisplayName"].as_str(),
    ) {
        Ok(v) => v,
        Err(err) => return err,
    };

    let to_recipients = match parse_outgoing_recipients(&payload["to"], "To") {
        Ok(list) => list,
        Err(msg) => return fail("invalid", &msg),
    };
    let cc_recipients = match parse_outgoing_recipients(&payload["cc"], "Cc") {
        Ok(list) => list,
        Err(msg) => return fail("invalid", &msg),
    };
    let bcc_recipients = match parse_outgoing_recipients(&payload["bcc"], "Bcc") {
        Ok(list) => list,
        Err(msg) => return fail("invalid", &msg),
    };
    let total_recipients = to_recipients.len() + cc_recipients.len() + bcc_recipients.len();
    if total_recipients == 0 {
        return fail("invalid", "Add a recipient.");
    }
    if total_recipients > MAX_OUTGOING_RECIPIENTS {
        return fail("invalid", "Add at most 1000 recipients per message.");
    }
    let to_list: Vec<String> = to_recipients
        .iter()
        .map(OutgoingRecipient::canonical)
        .collect();
    let cc_list: Vec<String> = cc_recipients
        .iter()
        .map(OutgoingRecipient::canonical)
        .collect();
    let bcc_list: Vec<String> = bcc_recipients
        .iter()
        .map(OutgoingRecipient::canonical)
        .collect();

    let subject = payload["subject"].as_str().unwrap_or("").trim();
    if subject.contains(['\r', '\n']) {
        return fail("invalid", "Subject cannot contain line breaks.");
    }
    let html_body = payload["body"].as_str().unwrap_or("");
    let text_body_owned = match payload["text"].as_str().filter(|s| !s.trim().is_empty()) {
        Some(t) => t.to_owned(),
        None => strip_html_tags(html_body),
    };
    let attachments = match resolve_outgoing_attachments(&db, &payload["attachments"]) {
        Ok(list) => list,
        Err(err) => return err,
    };

    let in_reply_to = payload["inReplyTo"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']));
    let references = payload["references"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']));

    let domain = from_addr.split('@').nth(1).unwrap_or("morrow.local");
    let message_id = format!("<{}.{domain}>", random_hex(12));
    let raw_rfc5322 = build_outgoing_rfc5322_message(
        &from_addr,
        &from_name,
        &to_recipients,
        &cc_recipients,
        subject,
        &message_id,
        in_reply_to,
        references,
        &text_body_owned,
        html_body,
        &attachments,
    );

    let attachment_fingerprints: Vec<Value> = attachments
        .iter()
        .map(|att| {
            json!({
                "blobId": att.blob_id,
                "filename": att.filename,
                "mimeType": att.mime_type,
                "size": att.data.len(),
                "sha256": att.sha256,
            })
        })
        .collect();
    let attachments_json_items: Vec<Value> = attachments
        .iter()
        .map(|att| {
            let mut item = json!({
                "id": att.blob_id,
                "filename": att.filename,
                "mimeType": att.mime_type,
                "size": att.data.len(),
                "storageUrl": format!("local:{}", att.blob_id),
                "sha256": att.sha256,
            });
            if let Some(ref cid) = att.content_id {
                item["contentId"] = json!(cid);
            }
            item
        })
        .collect();
    let attachments_json =
        serde_json::to_string(&attachments_json_items).unwrap_or_else(|_| "[]".to_owned());

    let request_id = payload["requestId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("send-{}", random_hex(8)), ToOwned::to_owned);
    let intent_payload = json!({
        "from": from_addr,
        "to": to_list,
        "cc": cc_list,
        "bcc": bcc_list,
        "subject": subject,
        "body": html_body,
        "attachments": attachment_fingerprints,
    });
    let intent_bytes = serde_json::to_vec(&intent_payload).unwrap_or_default();

    let mut journal = OutboxJournal::load(host.profile_dir());
    let existing_intent = match journal.prepare(
        host.profile_dir(),
        &request_id,
        &account.id,
        if account.mail_transport == "gmail_api" {
            "gmail.send"
        } else {
            "smtp.send"
        },
        &intent_bytes,
    ) {
        Ok(i) => i,
        Err(err) => return err,
    };
    if existing_intent.state == OutboxState::Confirmed {
        return ok(json!({
            "emailId": Value::Null,
            "messageId": message_id,
            "platform": account.mail_transport,
            "receiptId": existing_intent.receipt_id,
            "idempotentReplay": true,
        }));
    }

    let overrides = TestLoopbackEndpoints::from_env();
    let send_outcome = if account.mail_transport == "gmail_api" {
        send_via_gmail(
            host,
            &db,
            &account,
            &raw_rfc5322,
            payload["threadId"].as_str(),
            &overrides,
        )
    } else {
        let mut rcpts = Vec::new();
        let mut seen = HashSet::new();
        for rcpt in to_recipients
            .iter()
            .chain(cc_recipients.iter())
            .chain(bcc_recipients.iter())
        {
            if seen.insert(rcpt.bare_email.clone()) {
                rcpts.push(rcpt.bare_email.clone());
            }
        }
        send_via_smtp(
            host,
            &db,
            &account,
            &from_addr,
            &rcpts,
            &raw_rfc5322,
            &overrides,
        )
    };

    match send_outcome {
        SendOutcome::Confirmed { receipt_id } => {
            let _ = journal.record_outcome(
                host.profile_dir(),
                &request_id,
                OutboxState::Confirmed,
                Some(receipt_id.clone()),
            );
            let mut warning = String::new();
            let draft_id = payload["draftId"]
                .as_str()
                .or_else(|| payload["emailId"].as_str());
            let draft_rev = payload["draftRevision"].as_str();
            if draft_id.is_some_and(|s| !s.is_empty())
                && !cleanup_submitted_draft(&db, &account.id, draft_id, draft_rev)
            {
                warning = "The source draft was kept because its submitted revision could not be verified or has changed.".to_owned();
            }
            let email_id = file_sent_message_locally(
                &db,
                &SentMessageLocal {
                    account_id: &account.id,
                    rfc_message_id: &message_id,
                    from_addr: &from_addr,
                    from_display_name: &from_name,
                    to_list: &to_list,
                    cc_list: &cc_list,
                    bcc_list: &bcc_list,
                    in_reply_to,
                    thread_id: payload["threadId"].as_str(),
                    subject,
                    html_body,
                    text_body: &text_body_owned,
                    has_attachments: !attachments.is_empty(),
                    attachments_json: &attachments_json,
                    gmail_id: (account.mail_transport == "gmail_api")
                        .then_some(receipt_id.as_str()),
                },
            );
            let views = account_views(&db);
            host.emit_event(
                "mail:accountsUpdated",
                json!({ "source": "server", "accounts": views }),
            );
            let mut data = json!({
                "emailId": email_id,
                "messageId": message_id,
                "platform": account.mail_transport,
                "receiptId": receipt_id,
            });
            if !warning.is_empty() {
                data["warning"] = json!(warning);
            }
            ok(data)
        }
        SendOutcome::FailedPreSend { message } => {
            let _ = journal.record_outcome(
                host.profile_dir(),
                &request_id,
                OutboxState::FailedPreSend,
                None,
            );
            fail_send(&message, "not_sent")
        }
        SendOutcome::Unknown { message } => {
            let _ =
                journal.record_outcome(host.profile_dir(), &request_id, OutboxState::Unknown, None);
            record_unknown_delivery_recovery(
                &db,
                &account.id,
                &message_id,
                &intent_payload,
                &message,
            );
            fail_send(&message, "unknown")
        }
    }
}

enum SendOutcome {
    Confirmed { receipt_id: String },
    FailedPreSend { message: String },
    Unknown { message: String },
}

fn send_via_gmail(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    raw_rfc5322: &str,
    thread_id: Option<&str>,
    overrides: &TestLoopbackEndpoints,
) -> SendOutcome {
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
    let Some(mut blob) = blob_opt else {
        return SendOutcome::FailedPreSend {
            message: "Gmail credentials are unavailable.".to_owned(),
        };
    };
    let is_loopback = overrides
        .gmail_port
        .or(overrides.api_port)
        .or(overrides.token_port)
        .is_some();
    let Ok(session) = HttpSession::new(Duration::from_secs(20), Policy::none(), !is_loopback)
    else {
        return SendOutcome::FailedPreSend {
            message: "Runtime unavailable.".to_owned(),
        };
    };
    blob = match ensure_fresh_oauth_token_with_session(
        host,
        db,
        account,
        &key,
        &blob,
        overrides,
        Some(&session),
    ) {
        Ok(b) => b,
        Err(_) => {
            return SendOutcome::FailedPreSend {
                message: "Could not refresh Gmail credentials before sending.".to_owned(),
            }
        }
    };
    let encoded = URL_SAFE_NO_PAD.encode(raw_rfc5322.as_bytes());
    let mut body = json!({ "raw": encoded });
    if let Some(tid) = thread_id.filter(|s| !s.is_empty()) {
        body["threadId"] = json!(tid);
    }
    let url = if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
        format!("http://127.0.0.1:{port}/gmail/v1/users/me/messages/send")
    } else {
        "https://gmail.googleapis.com/gmail/v1/users/me/messages/send".to_owned()
    };
    let body_str = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_owned());
    let resp = session.block_on(async {
        session
            .client()
            .post(&url)
            .bearer_auth(&blob.access_token)
            .header("content-type", "application/json")
            .body(body_str)
            .send()
            .await
            .map_err(|e| e.is_connect())
    });
    match resp {
        Err(true) => SendOutcome::FailedPreSend {
            message: "Could not connect to Gmail to send.".to_owned(),
        },
        Err(false) => SendOutcome::Unknown {
            message: "The mail server did not confirm this message.".to_owned(),
        },
        Ok(r) => {
            let status = r.status().as_u16();
            let text = session
                .block_on(read_bounded_text(r, MAX_HTTP_BODY_BYTES))
                .unwrap_or_default();
            if !(200..300).contains(&status) {
                if status == 408 || status == 429 || status >= 500 {
                    return SendOutcome::Unknown {
                        message: "The mail server did not confirm this message.".to_owned(),
                    };
                }
                return SendOutcome::FailedPreSend {
                    message: format!("Gmail rejected the message (HTTP {status})."),
                };
            }
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let receipt_id = parsed["id"].as_str().unwrap_or("").trim().to_owned();
            if receipt_id.is_empty() {
                return SendOutcome::Unknown {
                    message: "Gmail did not return a confirmed message receipt.".to_owned(),
                };
            }
            SendOutcome::Confirmed { receipt_id }
        }
    }
}

fn send_via_smtp(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    from_addr: &str,
    rcpts: &[String],
    raw_rfc5322: &str,
    overrides: &TestLoopbackEndpoints,
) -> SendOutcome {
    if rcpts.is_empty() {
        return SendOutcome::FailedPreSend {
            message: "Add a recipient.".to_owned(),
        };
    }
    let auth_cmd = if account.auth_kind == "oauth2" {
        let cfg = load_google_client(host.profile_dir());
        let cid = cfg.as_ref().map(|c| c.client_id.as_str());
        let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
        let Some(mut blob) = blob_opt else {
            return SendOutcome::FailedPreSend {
                message: "SMTP OAuth credentials are unavailable.".to_owned(),
            };
        };
        blob = match ensure_fresh_oauth_token(host, db, account, &key, &blob, overrides) {
            Ok(b) => b,
            Err(_) => {
                return SendOutcome::FailedPreSend {
                    message: "Could not refresh SMTP OAuth credentials.".to_owned(),
                }
            }
        };
        format!(
            "AUTH XOAUTH2 {}\r\n",
            xoauth2_sasl_base64(&account.username, &blob.access_token)
        )
    } else {
        let Some(pw) = host
            .read_secret(&account.id)
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
        else {
            return SendOutcome::FailedPreSend {
                message: "SMTP password is unavailable.".to_owned(),
            };
        };
        format!(
            "AUTH PLAIN {}\r\n",
            plain_sasl_base64(&account.username, &pw)
        )
    };

    let is_loopback = overrides.smtp_port.is_some() || account.smtp_host == "127.0.0.1";
    let port = overrides.smtp_port.unwrap_or(account.smtp_port);
    let rt = match tokio_rt() {
        Ok(r) => r,
        Err(_) => {
            return SendOutcome::FailedPreSend {
                message: "Runtime unavailable.".to_owned(),
            }
        }
    };

    rt.block_on(async {
        let (mut reader, mut wr) = match connect_smtp_stream(
            &account.smtp_host,
            port,
            account.smtp_port,
            account.smtp_tls,
            is_loopback,
        )
        .await
        {
            Ok(s) => s,
            Err(msg) => return SendOutcome::FailedPreSend { message: msg },
        };
        if wr.write_all(b"EHLO morrow.local\r\n").await.is_err()
            || wr.flush().await.is_err()
            || read_smtp_reply_async(&mut reader)
                .await
                .is_none_or(|(c, _)| c != 250)
        {
            return SendOutcome::FailedPreSend {
                message: "SMTP EHLO failed.".to_owned(),
            };
        }
        if wr.write_all(auth_cmd.as_bytes()).await.is_err()
            || wr.flush().await.is_err()
            || read_smtp_reply_async(&mut reader)
                .await
                .is_none_or(|(c, _)| c != 235)
        {
            return SendOutcome::FailedPreSend {
                message: "SMTP authentication failed.".to_owned(),
            };
        }
        if wr
            .write_all(format!("MAIL FROM:<{from_addr}>\r\n").as_bytes())
            .await
            .is_err()
            || wr.flush().await.is_err()
            || read_smtp_reply_async(&mut reader)
                .await
                .is_none_or(|(c, _)| c != 250)
        {
            return SendOutcome::FailedPreSend {
                message: "Mail server rejected the sender address.".to_owned(),
            };
        }
        for rcpt in rcpts {
            if wr
                .write_all(format!("RCPT TO:<{rcpt}>\r\n").as_bytes())
                .await
                .is_err()
                || wr.flush().await.is_err()
                || read_smtp_reply_async(&mut reader)
                    .await
                    .is_none_or(|(c, _)| c != 250)
            {
                return SendOutcome::FailedPreSend {
                    message: "Mail server rejected a recipient address.".to_owned(),
                };
            }
        }
        if wr.write_all(b"DATA\r\n").await.is_err()
            || wr.flush().await.is_err()
            || read_smtp_reply_async(&mut reader)
                .await
                .is_none_or(|(c, _)| c != 354)
        {
            return SendOutcome::FailedPreSend {
                message: "Mail server rejected DATA command.".to_owned(),
            };
        }

        let stuffed = dot_stuff_smtp_body(raw_rfc5322.trim_end_matches("\r\n"));
        let wire = format!("{stuffed}\r\n.\r\n");
        if wr.write_all(wire.as_bytes()).await.is_err() || wr.flush().await.is_err() {
            return SendOutcome::Unknown {
                message: "The mail server disconnected before confirming delivery.".to_owned(),
            };
        }
        match read_smtp_reply_async(&mut reader).await {
            Some((250, line)) => {
                let _ = wr.write_all(b"QUIT\r\n").await;
                let _ = wr.flush().await;
                SendOutcome::Confirmed {
                    receipt_id: line.trim().to_owned(),
                }
            }
            _ => SendOutcome::Unknown {
                message: "The mail server did not confirm this message.".to_owned(),
            },
        }
    })
}

pub fn remove_account_cmd(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let mut db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let id = payload["accountId"]
        .as_str()
        .or_else(|| payload["id"].as_str())
        .unwrap_or("")
        .trim();
    if id.is_empty() || account_by_id(&db, id).is_none() {
        return fail("not-found", "That mailbox is no longer connected.");
    }
    for suffix in [
        "",
        ":organize",
        ":calendar",
        ":rules",
        ":vacation",
        ":bundle",
    ] {
        let _ = host.delete_secret(&format!("{id}{suffix}"));
    }
    if let Err(err) = crate::storage::remove_account(&mut db, id) {
        return err;
    }
    let views = account_views(&db);
    host.emit_event(
        "mail:accountsUpdated",
        json!({ "source": "server", "accounts": views }),
    );
    ok(Value::Bool(true))
}

pub fn set_account_label_cmd(host: &mut dyn SpokeHost, payload: &Value) -> Value {
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(err) => return err,
    };
    let id = payload["accountId"].as_str().unwrap_or("").trim();
    if id.is_empty() || account_by_id(&db, id).is_none() {
        return fail("account", "Choose an account.");
    }
    let trimmed = payload["label"].as_str().unwrap_or("").trim();
    if trimmed.chars().count() > 200 {
        return fail("label", "Use 200 characters or fewer.");
    }
    let val = if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    };
    if let Err(err) = crate::storage::set_account_label(&db, id, val) {
        return err;
    }
    let views = account_views(&db);
    host.emit_event(
        "mail:accountsUpdated",
        json!({ "source": "server", "accounts": views }),
    );
    let view = account_by_id(&db, id)
        .map(|row| account_view(&db, &row, 0))
        .unwrap_or(Value::Null);
    ok(view)
}

pub fn import_google_oauth_cmd(host: &dyn SpokeHost, payload: &Value) -> Value {
    let _lease = match GOOGLE_CLIENT_LEASE.acquire() {
        Ok(g) => g,
        Err(e) => {
            return fail_redacted(
                &e,
                "Finish or cancel Google sign-in before changing client.",
            )
        }
    };
    if payload["cancelled"].as_bool() == Some(true) {
        let mut status = crate::oauth_google::google_oauth_status(host.profile_dir());
        if let Some(obj) = status.as_object_mut() {
            obj.insert("cancelled".into(), json!(true));
        }
        return ok(status);
    }
    let raw = if let Some(s) = payload["json"].as_str().or_else(|| payload["raw"].as_str()) {
        s.to_owned()
    } else if let Some(path) = payload["filePath"].as_str().filter(|s| !s.is_empty()) {
        let bytes = match crate::storage::read_bounded_regular_file(
            std::path::Path::new(path),
            MAX_OAUTH_IMPORT_BYTES,
        ) {
            Ok(b) => b,
            Err(_) => {
                return fail(
                    "invalid_google_oauth",
                    "Choose a Google Desktop OAuth client JSON file.",
                )
            }
        };
        match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(_) => {
                return fail(
                    "invalid_google_oauth",
                    "Google Desktop OAuth JSON could not be read.",
                )
            }
        }
    } else {
        return fail("invalid_google_oauth", "Could not open the file picker.");
    };

    match crate::oauth_google::import_google_desktop_json(host.profile_dir(), &raw) {
        Ok(status) => ok(status),
        Err(err) => err,
    }
}

pub fn clear_google_oauth_cmd(host: &dyn SpokeHost) -> Value {
    let _lease = match GOOGLE_CLIENT_LEASE.acquire() {
        Ok(g) => g,
        Err(e) => {
            return fail_redacted(
                &e,
                "Finish or cancel Google sign-in before clearing client.",
            )
        }
    };
    match crate::oauth_google::clear_imported_google_desktop_json(host.profile_dir()) {
        Ok(status) => ok(status),
        Err(err) => err,
    }
}

pub fn oauth_status_cmd(host: &dyn SpokeHost) -> Value {
    let accounts = match crate::storage::open_mail_db_readonly(host.profile_dir()) {
        Ok(db) => crate::storage::list_accounts(&db),
        Err(_) => Vec::new(),
    };
    ok(crate::oauth_google::oauth_status_value(host, &accounts))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImapMoveOutcome {
    Moved { new_uid: i64, new_uid_validity: i64 },
    NotMoved { code: &'static str, message: String },
    Unknown { message: String },
}

pub fn prepare_gmail_organize_secret(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Option<String>, Value> {
    prepare_organize_secret(host, payload)
}

pub fn prepare_organize_secret(
    host: &mut dyn SpokeHost,
    payload: &Value,
) -> Result<Option<String>, Value> {
    let db = open_mail_db(host.profile_dir())?;
    let account_id = if let Some(email_id) = payload
        .get("emailId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let msg_acc: Option<String> = if table_exists(&db, "messages") {
            db.query_row(
                "SELECT account_id FROM messages WHERE id = ?1",
                [email_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None)
        } else {
            None
        };
        let Some(acc_id) = msg_acc else {
            return Ok(None);
        };
        if payload
            .get("accountId")
            .and_then(Value::as_str)
            .is_some_and(|hint| hint != acc_id)
        {
            return Ok(None);
        }
        acc_id
    } else if let Some(acc_id) = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        acc_id.to_owned()
    } else {
        return Ok(None);
    };
    let Some(account) = account_by_id(&db, &account_id) else {
        return Ok(None);
    };
    let provider = account.provider();
    if account.auth_kind != "oauth2" || !matches!(provider, "google" | "microsoft") {
        return Ok(None);
    }

    let overrides = TestLoopbackEndpoints::from_env();
    let configured_google = if provider == "google" {
        load_google_client(host.profile_dir())
    } else {
        None
    };
    let cid = configured_google.as_ref().map(|c| c.client_id.as_str());
    let (selected_key, selected_blob) = select_secret_key(host, &account, "organize", cid);

    let (key, blob, raw_str) = if let Some(b) = selected_blob {
        let raw = host
            .read_secret(&selected_key)
            .ok()
            .flatten()
            .unwrap_or_default();
        (selected_key, b, raw)
    } else {
        // Microsoft Graph requires `:organize` or `:bundle`; never fall back to primary `account.id` (IMAP/SMTP).
        let candidates: Vec<String> = if provider == "microsoft" {
            vec![
                format!("{}:organize", account.id),
                format!("{}:bundle", account.id),
            ]
        } else {
            vec![
                format!("{}:organize", account.id),
                format!("{}:bundle", account.id),
                account.id.clone(),
            ]
        };
        let mut found: Option<(String, StoredGrantBlob, String)> = None;
        for candidate in candidates {
            if let Ok(Some(raw)) = host.read_secret(&candidate) {
                if let Ok(parsed) = serde_json::from_str::<StoredGrantBlob>(&raw) {
                    found = Some((candidate, parsed, raw));
                    break;
                }
            }
        }
        let Some((k, b, raw)) = found else {
            return Ok(None);
        };
        let raw_val: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let is_loopback_api = raw_val
            .get("apiBaseUrl")
            .and_then(Value::as_str)
            .is_some_and(|u| u.starts_with("http://127.0.0.1:") || u.starts_with("http://[::1]:"));
        if b.refresh_token.is_empty()
            && b.effective_expiry_ms() == 0
            && b.google_client_id.is_none()
            && !b.access_token.is_empty()
            && is_loopback_api
        {
            return Ok(None);
        }
        (k, b, raw)
    };

    if provider == "google" {
        let Some(cfg) = configured_google else {
            return Err(fail_with(
                "oauth_not_ready",
                "Google Desktop OAuth configuration is unavailable.",
                0,
                true,
            ));
        };
        if let Err(err) =
            validate_google_client_id(blob.google_client_id.as_deref(), Some(&cfg.client_id))
        {
            return Err(fail_redacted(
                &err,
                "Google Desktop client changed. Sign in again.",
            ));
        }
    }

    let now = effective_now_ms(&overrides);
    if !blob.needs_refresh(now) && !blob.access_token.is_empty() {
        return Ok(Some(raw_str));
    }
    if blob.refresh_token.is_empty() {
        return Err(fail(
            "needs_auth",
            "Sign in again to reconnect this mailbox.",
        ));
    }

    let updated = ensure_fresh_oauth_token(host, &db, &account, &key, &blob, &overrides)?;
    let mut out_val = serde_json::to_value(&updated).unwrap_or(Value::Null);
    if let Ok(orig_val) = serde_json::from_str::<Value>(&raw_str) {
        if let Some(api_base) = orig_val.get("apiBaseUrl").and_then(Value::as_str) {
            if let Some(obj) = out_val.as_object_mut() {
                obj.insert("apiBaseUrl".to_owned(), json!(api_base));
            }
        }
    }
    Ok(Some(out_val.to_string()))
}

fn extract_imap_capabilities(lines: &[String]) -> Vec<String> {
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

async fn ensure_imap_move_or_uidplus_caps<R: AsyncBufReadExt + Unpin, W: AsyncWriteExt + Unpin>(
    reader: &mut R,
    wr: &mut W,
    caps: &mut Vec<String>,
    tag_num: &mut usize,
) -> Result<(bool, bool), String> {
    let has_cap = |list: &[String], name: &str| list.iter().any(|c| c.eq_ignore_ascii_case(name));
    if !has_cap(caps, "MOVE") && !has_cap(caps, "UIDPLUS") {
        let tag = format!("A{:03}", *tag_num);
        *tag_num += 1;
        let cmd = format!("{tag} CAPABILITY\r\n");
        wr.write_all(cmd.as_bytes())
            .await
            .map_err(|_| "IMAP CAPABILITY failed.".to_owned())?;
        wr.flush()
            .await
            .map_err(|_| "IMAP CAPABILITY failed.".to_owned())?;
        let (cap_ok, cap_line, cap_lines) = read_imap_tagged_bounded(reader, &tag).await?;
        if cap_ok {
            caps.extend(extract_imap_capabilities(&[cap_line]));
            caps.extend(extract_imap_capabilities(&cap_lines));
        }
    }
    Ok((has_cap(caps, "MOVE"), has_cap(caps, "UIDPLUS")))
}

async fn imap_uid_move_or_copy_expunge_async<
    R: AsyncBufReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
>(
    reader: &mut R,
    wr: &mut W,
    tag_num: &mut usize,
    uid: i64,
    dest_folder: &str,
    has_move: bool,
    has_uidplus: bool,
) -> ImapMoveOutcome {
    if has_imap_control_chars(dest_folder) || dest_folder.trim().is_empty() {
        return ImapMoveOutcome::NotMoved {
            code: "invalid",
            message: "Destination folder path contains unsupported control characters.".to_owned(),
        };
    }
    let dest_escaped = escape_imap_quoted(dest_folder);
    if has_move {
        let tag = format!("A{:03}", *tag_num);
        *tag_num += 1;
        let cmd = format!("{tag} UID MOVE {uid} \"{dest_escaped}\"\r\n");
        if wr.write_all(cmd.as_bytes()).await.is_err() || wr.flush().await.is_err() {
            return ImapMoveOutcome::NotMoved {
                code: "PROVIDER_ERROR",
                message: "Could not send IMAP UID MOVE; the original message was kept.".to_owned(),
            };
        }
        return match read_imap_tagged_bounded(reader, &tag).await {
            Ok((true, ok_line, mut lines)) => {
                lines.push(ok_line);
                let (new_uid_validity, new_uid) = extract_imap_copyuid(&lines).unwrap_or((0, 0));
                ImapMoveOutcome::Moved {
                    new_uid,
                    new_uid_validity,
                }
            }
            Ok((false, _, _)) => ImapMoveOutcome::NotMoved {
                code: "PROVIDER_ERROR",
                message: "IMAP server refused UID MOVE; the original message was kept.".to_owned(),
            },
            Err(_) => ImapMoveOutcome::Unknown {
                message:
                    "IMAP UID MOVE outcome is uncertain after sending. Refresh before retrying."
                        .to_owned(),
            },
        };
    }

    if !has_uidplus {
        return ImapMoveOutcome::NotMoved {
            code: "unsupported",
            message: "This IMAP server does not support RFC 6851 MOVE or UIDPLUS; the original message was kept without EXPUNGE."
                .to_owned(),
        };
    }

    let copy_tag = format!("A{:03}", *tag_num);
    *tag_num += 1;
    let copy_cmd = format!("{copy_tag} UID COPY {uid} \"{dest_escaped}\"\r\n");
    if wr.write_all(copy_cmd.as_bytes()).await.is_err() || wr.flush().await.is_err() {
        return ImapMoveOutcome::NotMoved {
            code: "PROVIDER_ERROR",
            message: "Could not send IMAP UID COPY; the original message was kept.".to_owned(),
        };
    }
    let (new_uid_validity, new_uid) = match read_imap_tagged_bounded(reader, &copy_tag).await {
        Ok((true, ok_line, mut lines)) => {
            lines.push(ok_line);
            extract_imap_copyuid(&lines).unwrap_or((0, 0))
        }
        Ok((false, _, _)) => {
            return ImapMoveOutcome::NotMoved {
                code: "PROVIDER_ERROR",
                message: "IMAP server refused UID COPY; the original message was kept.".to_owned(),
            };
        }
        Err(_) => {
            return ImapMoveOutcome::Unknown {
                message:
                    "IMAP UID COPY outcome is uncertain after sending. Refresh before retrying."
                        .to_owned(),
            };
        }
    };

    let store_tag = format!("A{:03}", *tag_num);
    *tag_num += 1;
    let store_cmd = format!("{store_tag} UID STORE {uid} +FLAGS.SILENT (\\Deleted)\r\n");
    if wr.write_all(store_cmd.as_bytes()).await.is_err()
        || wr.flush().await.is_err()
        || !matches!(
            read_imap_tagged_bounded(reader, &store_tag).await,
            Ok((true, _, _))
        )
    {
        return ImapMoveOutcome::Unknown {
            message: "Message was copied to the destination folder, but marking the source deleted could not be confirmed."
                .to_owned(),
        };
    }

    let expunge_tag = format!("A{:03}", *tag_num);
    *tag_num += 1;
    let expunge_cmd = format!("{expunge_tag} UID EXPUNGE {uid}\r\n");
    if wr.write_all(expunge_cmd.as_bytes()).await.is_err()
        || wr.flush().await.is_err()
        || !matches!(
            read_imap_tagged_bounded(reader, &expunge_tag).await,
            Ok((true, _, _))
        )
    {
        return ImapMoveOutcome::Unknown {
            message: "Message was copied to the destination folder, but UID EXPUNGE could not be confirmed."
                .to_owned(),
        };
    }

    ImapMoveOutcome::Moved {
        new_uid,
        new_uid_validity,
    }
}

pub fn move_imap_message(
    host: &mut dyn SpokeHost,
    account_id: &str,
    src_folder: &str,
    dest_folder: &str,
    uid: i64,
    uid_validity: i64,
) -> ImapMoveOutcome {
    if src_folder.trim().is_empty()
        || dest_folder.trim().is_empty()
        || has_imap_control_chars(src_folder)
        || has_imap_control_chars(dest_folder)
        || uid <= 0
    {
        return ImapMoveOutcome::NotMoved {
            code: "invalid",
            message: "Invalid IMAP folder path or message UID.".to_owned(),
        };
    }
    if src_folder == dest_folder {
        return ImapMoveOutcome::Moved {
            new_uid: uid,
            new_uid_validity: uid_validity,
        };
    }
    if !is_online() {
        return ImapMoveOutcome::NotMoved {
            code: "offline",
            message: "Connect to the internet before moving messages.".to_owned(),
        };
    }
    let account = {
        let db = match open_mail_db(host.profile_dir()) {
            Ok(c) => c,
            Err(_) => {
                return ImapMoveOutcome::NotMoved {
                    code: "mail_db",
                    message: "Local mail is still opening.".to_owned(),
                };
            }
        };
        let Some(acc) = account_by_id(&db, account_id) else {
            return ImapMoveOutcome::NotMoved {
                code: "not-found",
                message: "That mailbox is no longer connected.".to_owned(),
            };
        };
        acc
    };

    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let mut retry = ImapLoginRetry::default();

    loop {
        let (auth_cmd, used_oauth_token) =
            match imap_auth_command_from_host(host, &account, &overrides) {
                Ok(v) => v,
                Err(msg) => {
                    return ImapMoveOutcome::NotMoved {
                        code: "auth",
                        message: msg,
                    };
                }
            };
        let can_renew = used_oauth_token.is_some();
        let rt = match tokio_rt() {
            Ok(rt) => rt,
            Err(_) => {
                return ImapMoveOutcome::NotMoved {
                    code: "runtime",
                    message: "Could not start network runtime.".to_owned(),
                };
            }
        };
        enum StepOutcome {
            Done(ImapMoveOutcome),
            RetryAuth(String),
        }
        let step = rt.block_on(async {
            let (mut reader, mut wr, mut caps) = match connect_imap_stream(
                &account.imap_host,
                port,
                account.imap_port,
                account.imap_tls,
                is_loopback,
            )
            .await
            {
                Ok(v) => v,
                Err(msg) => {
                    return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                        code: "PROVIDER_ERROR",
                        message: msg,
                    });
                }
            };
            let (auth_ok_line, auth_lines) =
                match authenticate_imap_session_with_caps(&mut reader, &mut wr, &auth_cmd).await {
                    Ok(v) => v,
                    Err(("auth", msg)) => return StepOutcome::RetryAuth(msg),
                    Err((_, msg)) => {
                        return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                            code: "auth",
                            message: msg,
                        });
                    }
                };
            caps.extend(extract_imap_capabilities(&[auth_ok_line]));
            caps.extend(extract_imap_capabilities(&auth_lines));

            let mut tag_num = 2usize;
            let (has_move, has_uidplus) =
                match ensure_imap_move_or_uidplus_caps(&mut reader, &mut wr, &mut caps, &mut tag_num)
                    .await
                {
                    Ok(v) => v,
                    Err(msg) => {
                        return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                            code: "PROVIDER_ERROR",
                            message: msg,
                        });
                    }
                };
            if !has_move && !has_uidplus {
                let logout_tag = format!("A{tag_num:03}");
                let _ = wr.write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes()).await;
                let _ = wr.flush().await;
                return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                    code: "unsupported",
                    message: "This IMAP server does not support RFC 6851 MOVE or UIDPLUS; the original message was kept without EXPUNGE."
                        .to_owned(),
                });
            }

            let select_tag = format!("A{tag_num:03}");
            tag_num += 1;
            let select_cmd = format!(
                "{select_tag} SELECT \"{}\"\r\n",
                escape_imap_quoted(src_folder)
            );
            if wr.write_all(select_cmd.as_bytes()).await.is_err() || wr.flush().await.is_err() {
                return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                    code: "PROVIDER_ERROR",
                    message: "IMAP SELECT failed.".to_owned(),
                });
            }
            let (select_ok, select_line, select_lines) =
                match read_imap_tagged_bounded(&mut reader, &select_tag).await {
                    Ok(v) => v,
                    Err(msg) => {
                        return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                            code: "PROVIDER_ERROR",
                            message: msg,
                        });
                    }
                };
            if !select_ok || select_line.to_ascii_uppercase().contains("[READ-ONLY]") {
                let logout_tag = format!("A{tag_num:03}");
                let _ = wr.write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes()).await;
                let _ = wr.flush().await;
                return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                    code: "PROVIDER_ERROR",
                    message: "Source IMAP folder could not be opened for moving.".to_owned(),
                });
            }
            if uid_validity > 0 {
                if let Some(got_uv) = extract_imap_uidvalidity(&select_lines) {
                    if got_uv != uid_validity {
                        let logout_tag = format!("A{tag_num:03}");
                        let _ = wr.write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes()).await;
                        let _ = wr.flush().await;
                        return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                            code: "conflict",
                            message: "Source folder UIDVALIDITY changed; refresh before moving."
                                .to_owned(),
                        });
                    }
                }
            }

            let outcome = imap_uid_move_or_copy_expunge_async(
                &mut reader,
                &mut wr,
                &mut tag_num,
                uid,
                dest_folder,
                has_move,
                has_uidplus,
            )
            .await;
            let logout_tag = format!("A{tag_num:03}");
            let _ = wr.write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes()).await;
            let _ = wr.flush().await;
            StepOutcome::Done(outcome)
        });

        match step {
            StepOutcome::Done(outcome) => return outcome,
            StepOutcome::RetryAuth(msg) if retry.on_login_rejected(can_renew) => {
                if !force_imap_oauth_retry(host, &account, used_oauth_token.as_deref()) {
                    return ImapMoveOutcome::NotMoved {
                        code: "auth",
                        message: msg,
                    };
                }
            }
            StepOutcome::RetryAuth(msg) => {
                return ImapMoveOutcome::NotMoved {
                    code: "auth",
                    message: msg,
                };
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct RemoteMailAction {
    pub action_id: String,
    pub account_id: String,
    pub mail_transport: String,
    pub kind: String,
    pub unread: Option<i64>,
    pub starred: Option<i64>,
    pub permanent: bool,
    pub well: Option<String>,
    pub dest_well: Option<String>,
    pub src_folder: String,
    pub dest_folder: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: String,
    pub src_label_id: String,
    pub dest_label_id: String,
    pub src_well: String,
}

#[derive(Debug, Clone)]
pub enum RemoteActionOutcome {
    Completed {
        new_uid: Option<i64>,
        new_uid_validity: Option<i64>,
        gmail_labels: Option<Vec<String>>,
    },
    Deferred {
        code: &'static str,
        message: String,
    },
    Failed {
        code: &'static str,
        message: String,
    },
    Unknown {
        message: String,
    },
}

fn is_transient_imap_connect_error(msg: &str) -> bool {
    msg.contains("Timed out connecting")
        || msg.contains("Could not connect")
        || msg.contains("Could not resolve")
        || msg.contains("IMAP greeting timed out")
        || msg.contains("IMAP greeting failed")
}

fn gmail_modify_labels_for_action(
    action: &RemoteMailAction,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut add_labels = Vec::new();
    let mut remove_labels = Vec::new();
    let push_unique = |vec: &mut Vec<String>, val: &str| {
        if !val.is_empty() && !vec.iter().any(|x| x == val) {
            vec.push(val.to_owned());
        }
    };
    match action.kind.as_str() {
        "read" => match action.unread {
            Some(0) => push_unique(&mut remove_labels, "UNREAD"),
            Some(1) => push_unique(&mut add_labels, "UNREAD"),
            _ => return Err("Missing read target state.".to_owned()),
        },
        "star" => match action.starred {
            Some(1) => push_unique(&mut add_labels, "STARRED"),
            Some(0) => push_unique(&mut remove_labels, "STARRED"),
            _ => return Err("Missing star target state.".to_owned()),
        },
        "remove" | "undo" => {
            let is_archive = action.kind == "remove" && action.well.as_deref() == Some("archive");
            if is_archive {
                if action.src_label_id != "__gmail_all__" {
                    push_unique(&mut remove_labels, &action.src_label_id);
                }
                push_unique(&mut remove_labels, "INBOX");
                if matches!(action.src_well.as_str(), "deleteditems" | "trash") {
                    push_unique(&mut remove_labels, "TRASH");
                }
                if matches!(action.src_well.as_str(), "junkemail" | "spam" | "junk") {
                    push_unique(&mut remove_labels, "SPAM");
                }
            } else {
                if !action.dest_label_id.is_empty()
                    && action.dest_label_id != "__gmail_all__"
                    && action.dest_label_id != action.src_label_id
                {
                    push_unique(&mut add_labels, &action.dest_label_id);
                }
                if !action.src_label_id.is_empty()
                    && action.src_label_id != "__gmail_all__"
                    && action.src_label_id != action.dest_label_id
                {
                    push_unique(&mut remove_labels, &action.src_label_id);
                }
                if matches!(action.src_well.as_str(), "deleteditems" | "trash")
                    && action.dest_label_id != "TRASH"
                {
                    push_unique(&mut remove_labels, "TRASH");
                }
                if matches!(action.src_well.as_str(), "junkemail" | "spam" | "junk")
                    && action.dest_label_id != "SPAM"
                {
                    push_unique(&mut remove_labels, "SPAM");
                }
            }
        }
        _ => return Err("Unsupported mail action kind.".to_owned()),
    }
    Ok((add_labels, remove_labels))
}

fn publish_gmail_mail_actions(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    actions: &[RemoteMailAction],
) -> Vec<(String, RemoteActionOutcome)> {
    let defer_all = |code: &'static str, msg: &str| -> Vec<(String, RemoteActionOutcome)> {
        actions
            .iter()
            .map(|a| {
                (
                    a.action_id.clone(),
                    RemoteActionOutcome::Deferred {
                        code,
                        message: msg.to_owned(),
                    },
                )
            })
            .collect()
    };
    let fail_all = |code: &'static str, msg: &str| -> Vec<(String, RemoteActionOutcome)> {
        actions
            .iter()
            .map(|a| {
                (
                    a.action_id.clone(),
                    RemoteActionOutcome::Failed {
                        code,
                        message: msg.to_owned(),
                    },
                )
            })
            .collect()
    };

    if account.auth_kind != "oauth2" {
        return fail_all("auth", "Gmail account requires OAuth2 credentials.");
    }
    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(_) => return defer_all("mail_db", "Local mail is still opening."),
    };
    let overrides = TestLoopbackEndpoints::from_env();
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());

    let (mut key, mut blob, raw_api_base, is_loopback_no_refresh) = {
        let (sel_key, sel_blob) = select_secret_key(host, account, "imap", cid);
        if let Some(b) = sel_blob {
            let raw = host
                .read_secret(&sel_key)
                .ok()
                .flatten()
                .unwrap_or_default();
            let raw_val: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            let api_base = raw_val
                .get("apiBaseUrl")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            (sel_key, b, api_base, false)
        } else {
            let (org_key, org_blob) = select_secret_key(host, account, "organize", cid);
            if let Some(b) = org_blob {
                let raw = host
                    .read_secret(&org_key)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let raw_val: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                let api_base = raw_val
                    .get("apiBaseUrl")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                (org_key, b, api_base, false)
            } else {
                let mut found: Option<(String, StoredGrantBlob, Option<String>)> = None;
                for candidate in [
                    format!("{}:organize", account.id),
                    format!("{}:bundle", account.id),
                    account.id.clone(),
                ] {
                    if let Ok(Some(raw)) = host.read_secret(&candidate) {
                        if let Ok(parsed) = serde_json::from_str::<StoredGrantBlob>(&raw) {
                            let raw_val: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                            let api_base = raw_val
                                .get("apiBaseUrl")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned);
                            found = Some((candidate, parsed, api_base));
                            break;
                        }
                    }
                }
                let Some((k, b, api_base)) = found else {
                    return defer_all("needs_auth", "Gmail credentials are unavailable.");
                };
                let loopback_no_rt = b.refresh_token.is_empty()
                    && b.effective_expiry_ms() == 0
                    && b.google_client_id.is_none()
                    && !b.access_token.is_empty()
                    && api_base.as_deref().is_some_and(|u| {
                        u.starts_with("http://127.0.0.1:") || u.starts_with("http://[::1]:")
                    });
                (k, b, api_base, loopback_no_rt)
            }
        }
    };
    let _ = &mut key;

    let is_loopback = overrides
        .gmail_port
        .or(overrides.api_port)
        .or(overrides.token_port)
        .is_some()
        || raw_api_base
            .as_deref()
            .is_some_and(|u| u.starts_with("http://127.0.0.1:") || u.starts_with("http://[::1]:"));
    let session = match HttpSession::new(Duration::from_secs(15), Policy::none(), !is_loopback) {
        Ok(s) => s,
        Err(_) => return defer_all("runtime", "HTTP client setup failed."),
    };

    if !is_loopback_no_refresh {
        if let Some(ref c) = cfg {
            if validate_google_client_id(blob.google_client_id.as_deref(), Some(&c.client_id))
                .is_err()
            {
                return fail_all(
                    "google_client_changed",
                    "Google Desktop client changed. Sign in again.",
                );
            }
        }
        match ensure_fresh_oauth_token_with_session(
            host,
            &db,
            account,
            &key,
            &blob,
            &overrides,
            Some(&session),
        ) {
            Ok(updated) => blob = updated,
            Err(err_val) => {
                let se = SyncError::from_error_value(&err_val);
                if matches!(se.code, "provider_unavailable" | "needs_auth") {
                    return defer_all(se.code, &se.message);
                }
                return fail_all(se.code, &se.message);
            }
        }
    }

    let base = if let Some(port) = overrides.gmail_port.or(overrides.api_port) {
        format!("http://127.0.0.1:{port}/gmail/v1/users/me")
    } else if let Some(ref api_base) = raw_api_base {
        let trimmed = api_base.trim_end_matches('/');
        if trimmed.starts_with("http://127.0.0.1:")
            || trimmed.starts_with("http://[::1]:")
            || trimmed.starts_with("https://gmail.googleapis.com")
        {
            trimmed.to_owned()
        } else {
            "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
        }
    } else {
        "https://gmail.googleapis.com/gmail/v1/users/me".to_owned()
    };

    let mut refreshed_401 = false;
    let mut results = Vec::with_capacity(actions.len());
    for action in actions {
        let gid = action.gmail_id.trim();
        if gid.is_empty() {
            results.push((
                action.action_id.clone(),
                RemoteActionOutcome::Failed {
                    code: "invalid",
                    message: "Message has no Gmail ID.".to_owned(),
                },
            ));
            continue;
        }
        let (add_labels, remove_labels) = match gmail_modify_labels_for_action(action) {
            Ok(v) => v,
            Err(msg) => {
                results.push((
                    action.action_id.clone(),
                    RemoteActionOutcome::Failed {
                        code: "invalid",
                        message: msg,
                    },
                ));
                continue;
            }
        };
        if add_labels.is_empty() && remove_labels.is_empty() {
            results.push((
                action.action_id.clone(),
                RemoteActionOutcome::Completed {
                    new_uid: None,
                    new_uid_validity: None,
                    gmail_labels: None,
                },
            ));
            continue;
        }
        let Ok(mut url) = Url::parse(&format!("{base}/messages")) else {
            results.push((
                action.action_id.clone(),
                RemoteActionOutcome::Failed {
                    code: "invalid",
                    message: "Invalid Gmail modify URL.".to_owned(),
                },
            ));
            continue;
        };
        if url
            .path_segments_mut()
            .map(|mut segs| {
                segs.push(gid);
                segs.push("modify");
            })
            .is_err()
        {
            results.push((
                action.action_id.clone(),
                RemoteActionOutcome::Failed {
                    code: "invalid",
                    message: "Invalid Gmail message ID.".to_owned(),
                },
            ));
            continue;
        }
        let modify_url = url.to_string();
        let req_body = json!({
            "addLabelIds": add_labels,
            "removeLabelIds": remove_labels,
        });

        let outcome = loop {
            enum HttpStep {
                Ok(Option<Vec<String>>),
                Unauthorized,
                RateLimited,
                Rejected(u16),
                Uncertain(String),
                ConnectFailed,
            }
            let step = session.block_on(async {
                let resp = match session
                    .client()
                    .post(&modify_url)
                    .bearer_auth(&blob.access_token)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(req_body.to_string())
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(err) => {
                        if err.is_connect() {
                            return HttpStep::ConnectFailed;
                        }
                        return HttpStep::Uncertain(
                            "Gmail action outcome is uncertain after sending. Refresh before retrying."
                                .to_owned(),
                        );
                    }
                };
                let status = resp.status().as_u16();
                let body_txt = read_bounded_text(resp, MAX_HTTP_BODY_BYTES)
                    .await
                    .unwrap_or_default();
                if (200..300).contains(&status) {
                    let labels = serde_json::from_str::<Value>(&body_txt)
                        .ok()
                        .and_then(|v| {
                            v.get("labelIds").and_then(Value::as_array).map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect::<Vec<_>>()
                            })
                        });
                    HttpStep::Ok(labels)
                } else if status == 401 {
                    HttpStep::Unauthorized
                } else if status == 429 {
                    HttpStep::RateLimited
                } else if (400..500).contains(&status) {
                    HttpStep::Rejected(status)
                } else {
                    HttpStep::Uncertain(format!(
                        "Gmail returned an uncertain response (HTTP {status}). Refresh before retrying."
                    ))
                }
            });
            match step {
                HttpStep::Ok(gmail_labels) => {
                    break RemoteActionOutcome::Completed {
                        new_uid: None,
                        new_uid_validity: None,
                        gmail_labels,
                    };
                }
                HttpStep::Unauthorized if !refreshed_401 && !is_loopback_no_refresh => {
                    refreshed_401 = true;
                    match force_refresh_oauth_token_with_session(
                        host,
                        &db,
                        account,
                        &key,
                        &blob,
                        &blob.access_token,
                        &overrides,
                        Some(&session),
                    ) {
                        Ok(updated) => {
                            blob = updated;
                            continue;
                        }
                        Err(err_val) => {
                            let se = SyncError::from_error_value(&err_val);
                            if matches!(se.code, "provider_unavailable" | "needs_auth") {
                                break RemoteActionOutcome::Deferred {
                                    code: se.code,
                                    message: se.message,
                                };
                            }
                            break RemoteActionOutcome::Failed {
                                code: se.code,
                                message: se.message,
                            };
                        }
                    }
                }
                HttpStep::Unauthorized => {
                    set_auth_error(&db, &account.id, Some(REAUTH_PROMPT));
                    break RemoteActionOutcome::Deferred {
                        code: "needs_auth",
                        message: REAUTH_PROMPT.to_owned(),
                    };
                }
                HttpStep::RateLimited | HttpStep::ConnectFailed => {
                    break RemoteActionOutcome::Deferred {
                        code: "provider_unavailable",
                        message: "Gmail is temporarily unavailable. Will retry on next sync."
                            .to_owned(),
                    };
                }
                HttpStep::Rejected(status) => {
                    break RemoteActionOutcome::Failed {
                        code: "PROVIDER_ERROR",
                        message: format!("Gmail rejected the action (HTTP {status})."),
                    };
                }
                HttpStep::Uncertain(msg) => {
                    break RemoteActionOutcome::Unknown { message: msg };
                }
            }
        };
        results.push((action.action_id.clone(), outcome));
    }
    results
}

fn publish_imap_mail_actions(
    host: &mut dyn SpokeHost,
    account: &AccountRecord,
    actions: &[RemoteMailAction],
) -> Vec<(String, RemoteActionOutcome)> {
    let mut results: Vec<(String, RemoteActionOutcome)> = Vec::with_capacity(actions.len());
    let mut valid_actions: Vec<&RemoteMailAction> = Vec::new();
    for action in actions {
        if action.src_folder.trim().is_empty()
            || has_imap_control_chars(&action.src_folder)
            || action.uid <= 0
        {
            results.push((
                action.action_id.clone(),
                RemoteActionOutcome::Failed {
                    code: "invalid",
                    message: "Invalid IMAP folder path or message UID.".to_owned(),
                },
            ));
            continue;
        }
        if matches!(action.kind.as_str(), "remove" | "undo") && !action.permanent {
            if action.dest_folder.trim().is_empty() || has_imap_control_chars(&action.dest_folder) {
                results.push((
                    action.action_id.clone(),
                    RemoteActionOutcome::Failed {
                        code: "invalid",
                        message: "Invalid destination IMAP folder path.".to_owned(),
                    },
                ));
                continue;
            }
            if action.src_folder == action.dest_folder {
                results.push((
                    action.action_id.clone(),
                    RemoteActionOutcome::Completed {
                        new_uid: Some(action.uid),
                        new_uid_validity: Some(action.uid_validity),
                        gmail_labels: None,
                    },
                ));
                continue;
            }
        }
        if !matches!(action.kind.as_str(), "read" | "star" | "remove" | "undo") {
            results.push((
                action.action_id.clone(),
                RemoteActionOutcome::Failed {
                    code: "invalid",
                    message: "Unsupported IMAP action.".to_owned(),
                },
            ));
            continue;
        }
        valid_actions.push(action);
    }
    if valid_actions.is_empty() {
        return results;
    }

    let db = match open_mail_db(host.profile_dir()) {
        Ok(c) => c,
        Err(_) => {
            for a in valid_actions {
                results.push((
                    a.action_id.clone(),
                    RemoteActionOutcome::Deferred {
                        code: "mail_db",
                        message: "Local mail is still opening.".to_owned(),
                    },
                ));
            }
            return results;
        }
    };

    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let mut retry = ImapLoginRetry::default();
    let needs_move_or_uidplus = valid_actions
        .iter()
        .any(|a| matches!(a.kind.as_str(), "remove" | "undo"));

    loop {
        let (auth_cmd, used_oauth_token) = match imap_auth_command(host, &db, account, &overrides) {
            Ok(v) => v,
            Err(se) => {
                for a in valid_actions {
                    let out = if matches!(se.code, "provider_unavailable" | "needs_auth") {
                        RemoteActionOutcome::Deferred {
                            code: se.code,
                            message: se.message.clone(),
                        }
                    } else {
                        RemoteActionOutcome::Failed {
                            code: se.code,
                            message: se.message.clone(),
                        }
                    };
                    results.push((a.action_id.clone(), out));
                }
                return results;
            }
        };
        let can_renew = used_oauth_token.is_some();
        let rt = match tokio_rt() {
            Ok(rt) => rt,
            Err(_) => {
                for a in valid_actions {
                    results.push((
                        a.action_id.clone(),
                        RemoteActionOutcome::Deferred {
                            code: "runtime",
                            message: "Could not start network runtime.".to_owned(),
                        },
                    ));
                }
                return results;
            }
        };

        enum SessionStep {
            Done(Vec<(String, RemoteActionOutcome)>),
            RetryAuth(String),
        }

        let step = rt.block_on(async {
            let (mut reader, mut wr, mut caps) = match connect_imap_stream(
                &account.imap_host,
                port,
                account.imap_port,
                account.imap_tls,
                is_loopback,
            )
            .await
            {
                Ok(v) => v,
                Err(msg) => {
                    let transient = is_transient_imap_connect_error(&msg);
                    let batch = valid_actions
                        .iter()
                        .map(|a| {
                            let out = if transient {
                                RemoteActionOutcome::Deferred {
                                    code: "provider_unavailable",
                                    message: msg.clone(),
                                }
                            } else {
                                RemoteActionOutcome::Failed {
                                    code: "PROVIDER_ERROR",
                                    message: msg.clone(),
                                }
                            };
                            (a.action_id.clone(), out)
                        })
                        .collect();
                    return SessionStep::Done(batch);
                }
            };

            let (auth_ok_line, auth_lines) =
                match authenticate_imap_session_with_caps(&mut reader, &mut wr, &auth_cmd).await {
                    Ok(v) => v,
                    Err(("auth", msg)) => return SessionStep::RetryAuth(msg),
                    Err((_, msg)) => {
                        let batch = valid_actions
                            .iter()
                            .map(|a| {
                                (
                                    a.action_id.clone(),
                                    RemoteActionOutcome::Failed {
                                        code: "auth",
                                        message: msg.clone(),
                                    },
                                )
                            })
                            .collect();
                        return SessionStep::Done(batch);
                    }
                };
            caps.extend(extract_imap_capabilities(&[auth_ok_line]));
            caps.extend(extract_imap_capabilities(&auth_lines));

            let mut tag_num = 2usize;
            let (has_move, has_uidplus) = if needs_move_or_uidplus {
                match ensure_imap_move_or_uidplus_caps(
                    &mut reader,
                    &mut wr,
                    &mut caps,
                    &mut tag_num,
                )
                .await
                {
                    Ok(v) => v,
                    Err(msg) => {
                        let batch = valid_actions
                            .iter()
                            .map(|a| {
                                (
                                    a.action_id.clone(),
                                    RemoteActionOutcome::Deferred {
                                        code: "provider_unavailable",
                                        message: msg.clone(),
                                    },
                                )
                            })
                            .collect();
                        return SessionStep::Done(batch);
                    }
                }
            } else {
                (false, false)
            };

            let mut selected_folder: Option<(String, Option<i64>)> = None;
            let mut batch_outcomes: Vec<(String, RemoteActionOutcome)> =
                Vec::with_capacity(valid_actions.len());
            let mut connection_broken = false;

            for action in &valid_actions {
                if connection_broken {
                    batch_outcomes.push((
                        action.action_id.clone(),
                        RemoteActionOutcome::Deferred {
                            code: "provider_unavailable",
                            message: "IMAP connection ended before sending this action.".to_owned(),
                        },
                    ));
                    continue;
                }

                let need_select = selected_folder
                    .as_ref()
                    .is_none_or(|(f, _)| f != &action.src_folder);
                if need_select {
                    let select_tag = format!("A{tag_num:03}");
                    tag_num += 1;
                    let select_cmd = format!(
                        "{select_tag} SELECT \"{}\"\r\n",
                        escape_imap_quoted(&action.src_folder)
                    );
                    if wr.write_all(select_cmd.as_bytes()).await.is_err()
                        || wr.flush().await.is_err()
                    {
                        connection_broken = true;
                        batch_outcomes.push((
                            action.action_id.clone(),
                            RemoteActionOutcome::Deferred {
                                code: "provider_unavailable",
                                message: "IMAP SELECT failed.".to_owned(),
                            },
                        ));
                        continue;
                    }
                    let (select_ok, select_line, select_lines) =
                        match read_imap_tagged_bounded(&mut reader, &select_tag).await {
                            Ok(v) => v,
                            Err(msg) => {
                                connection_broken = true;
                                batch_outcomes.push((
                                    action.action_id.clone(),
                                    RemoteActionOutcome::Deferred {
                                        code: "provider_unavailable",
                                        message: msg,
                                    },
                                ));
                                continue;
                            }
                        };
                    if !select_ok || select_line.to_ascii_uppercase().contains("[READ-ONLY]") {
                        selected_folder = None;
                        batch_outcomes.push((
                            action.action_id.clone(),
                            RemoteActionOutcome::Failed {
                                code: "PROVIDER_ERROR",
                                message: "Source IMAP folder could not be opened for updating."
                                    .to_owned(),
                            },
                        ));
                        continue;
                    }
                    let got_uv = extract_imap_uidvalidity(&select_lines);
                    selected_folder = Some((action.src_folder.clone(), got_uv));
                }

                if action.uid_validity > 0 {
                    if let Some((_, Some(got_uv))) = selected_folder {
                        if got_uv != action.uid_validity {
                            batch_outcomes.push((
                                action.action_id.clone(),
                                RemoteActionOutcome::Failed {
                                    code: "conflict",
                                    message: "Source folder UIDVALIDITY changed; refresh before acting again."
                                        .to_owned(),
                                },
                            ));
                            continue;
                        }
                    }
                }

                let out = match action.kind.as_str() {
                    "read" | "star" => {
                        let (op, flag) = if action.kind == "read" {
                            if action.unread == Some(0) {
                                ("+FLAGS.SILENT", "\\Seen")
                            } else {
                                ("-FLAGS.SILENT", "\\Seen")
                            }
                        } else if action.starred == Some(1) {
                            ("+FLAGS.SILENT", "\\Flagged")
                        } else {
                            ("-FLAGS.SILENT", "\\Flagged")
                        };
                        let tag = format!("A{tag_num:03}");
                        tag_num += 1;
                        let cmd = format!("{tag} UID STORE {} {op} ({flag})\r\n", action.uid);
                        if wr.write_all(cmd.as_bytes()).await.is_err() || wr.flush().await.is_err()
                        {
                            connection_broken = true;
                            RemoteActionOutcome::Deferred {
                                code: "provider_unavailable",
                                message: "Could not send IMAP UID STORE.".to_owned(),
                            }
                        } else {
                            match read_imap_tagged_bounded(&mut reader, &tag).await {
                                Ok((true, _, _)) => RemoteActionOutcome::Completed {
                                    new_uid: None,
                                    new_uid_validity: None,
                                    gmail_labels: None,
                                },
                                Ok((false, _, _)) => RemoteActionOutcome::Failed {
                                    code: "PROVIDER_ERROR",
                                    message: "IMAP server refused flag update.".to_owned(),
                                },
                                Err(_) => {
                                    connection_broken = true;
                                    RemoteActionOutcome::Unknown {
                                        message: "IMAP UID STORE outcome is uncertain after sending. Refresh before retrying."
                                            .to_owned(),
                                    }
                                }
                            }
                        }
                    }
                    "remove" if action.permanent => {
                        if !has_uidplus {
                            RemoteActionOutcome::Failed {
                                code: "unsupported",
                                message: "This IMAP server does not support UIDPLUS; permanent delete was not sent."
                                    .to_owned(),
                            }
                        } else {
                            let store_tag = format!("A{tag_num:03}");
                            tag_num += 1;
                            let store_cmd = format!(
                                "{store_tag} UID STORE {} +FLAGS.SILENT (\\Deleted)\r\n",
                                action.uid
                            );
                            if wr.write_all(store_cmd.as_bytes()).await.is_err()
                                || wr.flush().await.is_err()
                            {
                                connection_broken = true;
                                RemoteActionOutcome::Deferred {
                                    code: "provider_unavailable",
                                    message: "Could not send IMAP delete flag.".to_owned(),
                                }
                            } else {
                                match read_imap_tagged_bounded(&mut reader, &store_tag).await {
                                    Ok((true, _, _)) => {
                                        let exp_tag = format!("A{tag_num:03}");
                                        tag_num += 1;
                                        let exp_cmd =
                                            format!("{exp_tag} UID EXPUNGE {}\r\n", action.uid);
                                        if wr.write_all(exp_cmd.as_bytes()).await.is_err()
                                            || wr.flush().await.is_err()
                                            || !matches!(
                                                read_imap_tagged_bounded(&mut reader, &exp_tag)
                                                    .await,
                                                Ok((true, _, _))
                                            )
                                        {
                                            connection_broken = true;
                                            RemoteActionOutcome::Unknown {
                                                message: "Message was marked deleted, but UID EXPUNGE could not be confirmed."
                                                    .to_owned(),
                                            }
                                        } else {
                                            RemoteActionOutcome::Completed {
                                                new_uid: None,
                                                new_uid_validity: None,
                                                gmail_labels: None,
                                            }
                                        }
                                    }
                                    Ok((false, _, _)) => RemoteActionOutcome::Failed {
                                        code: "PROVIDER_ERROR",
                                        message: "IMAP server refused marking message deleted."
                                            .to_owned(),
                                    },
                                    Err(_) => {
                                        connection_broken = true;
                                        RemoteActionOutcome::Unknown {
                                            message: "IMAP permanent delete outcome is uncertain after sending."
                                                .to_owned(),
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "remove" | "undo" => {
                        match imap_uid_move_or_copy_expunge_async(
                            &mut reader,
                            &mut wr,
                            &mut tag_num,
                            action.uid,
                            &action.dest_folder,
                            has_move,
                            has_uidplus,
                        )
                        .await
                        {
                            ImapMoveOutcome::Moved {
                                new_uid,
                                new_uid_validity,
                            } => RemoteActionOutcome::Completed {
                                new_uid: Some(new_uid),
                                new_uid_validity: Some(new_uid_validity),
                                gmail_labels: None,
                            },
                            ImapMoveOutcome::NotMoved { code, message } => {
                                RemoteActionOutcome::Failed { code, message }
                            }
                            ImapMoveOutcome::Unknown { message } => {
                                connection_broken = true;
                                RemoteActionOutcome::Unknown { message }
                            }
                        }
                    }
                    _ => RemoteActionOutcome::Failed {
                        code: "invalid",
                        message: "Unsupported IMAP action.".to_owned(),
                    },
                };
                batch_outcomes.push((action.action_id.clone(), out));
            }

            if !connection_broken {
                let logout_tag = format!("A{tag_num:03}");
                let _ = wr
                    .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                    .await;
                let _ = wr.flush().await;
            }
            SessionStep::Done(batch_outcomes)
        });

        match step {
            SessionStep::Done(batch) => {
                results.extend(batch);
                return results;
            }
            SessionStep::RetryAuth(msg) if retry.on_login_rejected(can_renew) => {
                if !force_imap_oauth_retry(host, account, used_oauth_token.as_deref()) {
                    let out_tpl = if account.auth_kind == "oauth2" {
                        set_auth_error(&db, &account.id, Some(REAUTH_PROMPT));
                        RemoteActionOutcome::Deferred {
                            code: "needs_auth",
                            message: REAUTH_PROMPT.to_owned(),
                        }
                    } else {
                        RemoteActionOutcome::Failed {
                            code: "auth",
                            message: msg,
                        }
                    };
                    for a in valid_actions {
                        results.push((a.action_id.clone(), out_tpl.clone()));
                    }
                    return results;
                }
            }
            SessionStep::RetryAuth(msg) => {
                let out_tpl = if account.auth_kind == "oauth2" {
                    set_auth_error(&db, &account.id, Some(REAUTH_PROMPT));
                    RemoteActionOutcome::Deferred {
                        code: "needs_auth",
                        message: REAUTH_PROMPT.to_owned(),
                    }
                } else {
                    RemoteActionOutcome::Failed {
                        code: "auth",
                        message: msg,
                    }
                };
                for a in valid_actions {
                    results.push((a.action_id.clone(), out_tpl.clone()));
                }
                return results;
            }
        }
    }
}

pub fn publish_remote_mail_actions(
    host: &mut dyn SpokeHost,
    account_id: &str,
    actions: &[RemoteMailAction],
) -> Vec<(String, RemoteActionOutcome)> {
    if actions.is_empty() {
        return Vec::new();
    }
    if !is_online() {
        return actions
            .iter()
            .map(|a| {
                (
                    a.action_id.clone(),
                    RemoteActionOutcome::Deferred {
                        code: "offline",
                        message: "Connect to the internet to sync changes.".to_owned(),
                    },
                )
            })
            .collect();
    }
    let account = {
        let db = match open_mail_db(host.profile_dir()) {
            Ok(c) => c,
            Err(_) => {
                return actions
                    .iter()
                    .map(|a| {
                        (
                            a.action_id.clone(),
                            RemoteActionOutcome::Deferred {
                                code: "mail_db",
                                message: "Local mail is still opening.".to_owned(),
                            },
                        )
                    })
                    .collect();
            }
        };
        let Some(acc) = account_by_id(&db, account_id) else {
            return actions
                .iter()
                .map(|a| {
                    (
                        a.action_id.clone(),
                        RemoteActionOutcome::Failed {
                            code: "not-found",
                            message: "That mailbox is no longer connected.".to_owned(),
                        },
                    )
                })
                .collect();
        };
        acc
    };

    if account.mail_transport == "gmail_api" {
        publish_gmail_mail_actions(host, &account, actions)
    } else {
        publish_imap_mail_actions(host, &account, actions)
    }
}

#[derive(Debug, Clone)]
struct PlannedRuleStep {
    uid: i64,
    rule_id: Option<String>,
    mark_read: bool,
    star: bool,
    dest_folder: Option<String>,
}

#[derive(Debug, Clone)]
struct AppliedRuleStep {
    uid: i64,
    mark_read: bool,
    star: bool,
    moved: Option<(String, i64, i64)>,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn execute_imap_on_sync_rules(
    host: &mut dyn SpokeHost,
    db: &mut rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
    eff_uv: i64,
    all_server_uids: &HashSet<i64>,
    rows: &[OwnedImapRow],
    planner: ImapRulePlanner,
) {
    execute_imap_on_sync_rules_with_prev_uv(
        host,
        db,
        account,
        folder_id,
        0,
        eff_uv,
        all_server_uids,
        rows,
        planner,
    );
}

#[allow(clippy::too_many_arguments)]
fn execute_imap_on_sync_rules_with_prev_uv(
    host: &mut dyn SpokeHost,
    db: &mut rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
    prev_uv: i64,
    eff_uv: i64,
    all_server_uids: &HashSet<i64>,
    rows: &[OwnedImapRow],
    planner: ImapRulePlanner,
) {
    let folders = folders_for(db, &account.id);
    let is_inbox = folder_id.eq_ignore_ascii_case("INBOX")
        || folders
            .iter()
            .any(|f| f.path == folder_id && f.well_known.as_deref() == Some("inbox"));
    if !is_inbox || !table_exists(db, "inbox_rules") || !table_exists(db, "messages") {
        return;
    }

    let mut rcols = table_columns(db, "inbox_rules");
    if !rcols.contains("uid_validity")
        && db
            .execute(
                "ALTER TABLE inbox_rules ADD COLUMN uid_validity INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .is_ok()
    {
        rcols.insert("uid_validity".to_owned());
    }
    let has_rule_uv_col = rcols.contains("uid_validity");
    let folder_uv = folders
        .iter()
        .find(|f| f.path == folder_id)
        .map_or(0, |f| f.uid_validity);
    let folder_uv_changed = eff_uv > 0
        && ((prev_uv > 0 && prev_uv != eff_uv) || (folder_uv > 0 && folder_uv != eff_uv));

    let blocked_rule_ids: HashSet<String> = if table_exists(db, "blocked_sender_rules") {
        db.prepare("SELECT rule_id FROM blocked_sender_rules WHERE account_id = ?1")
            .ok()
            .and_then(|mut stmt| {
                stmt.query_map([&account.id], |r| r.get::<_, String>(0))
                    .ok()
                    .map(|it| it.filter_map(Result::ok).collect())
            })
            .unwrap_or_default()
    } else {
        HashSet::new()
    };

    let mut rules_vec = Vec::new();
    let mut enabled_rules: Vec<(String, i64)> = Vec::new();
    let mut rules_to_sync_uv: Vec<(String, bool)> = Vec::new();
    let mut min_since_uid: Option<i64> = None;
    {
        let rule_uv_expr = if has_rule_uv_col {
            "COALESCE(uid_validity, 0)"
        } else {
            "0"
        };
        let rule_sql = format!(
            "SELECT id, name, enabled, match_json, actions_json, since_uid, position, {rule_uv_expr}
             FROM inbox_rules WHERE account_id = ?1 ORDER BY position ASC, id ASC"
        );
        let Ok(mut stmt) = db.prepare(&rule_sql) else {
            return;
        };
        let Ok(rule_rows) = stmt.query_map([&account.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        }) else {
            return;
        };
        for (id, name, enabled, match_raw, actions_raw, raw_since_uid, position, rule_uv) in
            rule_rows.flatten()
        {
            let rule_uv_changed =
                eff_uv > 0 && (folder_uv_changed || (rule_uv > 0 && rule_uv != eff_uv));
            let since_uid = if rule_uv_changed { 0 } else { raw_since_uid };
            if rule_uv_changed {
                rules_to_sync_uv.push((id.clone(), true));
            } else if eff_uv > 0 && rule_uv == 0 {
                rules_to_sync_uv.push((id.clone(), false));
            }
            if enabled != 0 {
                min_since_uid = Some(min_since_uid.map_or(since_uid, |cur| cur.min(since_uid)));
                enabled_rules.push((id.clone(), since_uid));
            }
            let kind = if blocked_rule_ids.contains(&id) {
                "block_sender"
            } else {
                "general"
            };
            let match_val: Value = serde_json::from_str(&match_raw).unwrap_or_else(|_| json!({}));
            let actions_val: Value =
                serde_json::from_str(&actions_raw).unwrap_or_else(|_| json!({}));
            rules_vec.push(json!({
                "id": id,
                "name": name,
                "enabled": enabled != 0,
                "kind": kind,
                "match": match_val,
                "actions": actions_val,
                "sinceUid": since_uid,
                "position": position,
            }));
        }
    }
    for (rule_id, reset_since) in rules_to_sync_uv {
        if reset_since && has_rule_uv_col {
            let _ = db.execute(
                "UPDATE inbox_rules SET since_uid = 0, uid_validity = ?1 WHERE account_id = ?2 AND id = ?3",
                params![eff_uv, account.id, rule_id],
            );
        } else if reset_since {
            let _ = db.execute(
                "UPDATE inbox_rules SET since_uid = 0 WHERE account_id = ?1 AND id = ?2",
                params![account.id, rule_id],
            );
        } else if has_rule_uv_col && eff_uv > 0 {
            let _ = db.execute(
                "UPDATE inbox_rules SET uid_validity = ?1 WHERE account_id = ?2 AND id = ?3",
                params![eff_uv, account.id, rule_id],
            );
        }
    }
    let Some(min_since) = min_since_uid else {
        return;
    };

    let max_inbox_uid = all_server_uids
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(rows.iter().map(|r| r.uid).max().unwrap_or(0));

    let mcols = table_columns(db, "messages");
    let has_from_addr_col = mcols.contains("from_address");
    let has_attachments_col = mcols.contains("has_attachments");
    let has_pending = mcols.contains("draft_pending");
    let has_is_draft = mcols.contains("is_draft");
    let not_pending = match (has_pending, has_is_draft) {
        (true, true) => "COALESCE(draft_pending, 0) = 0 AND COALESCE(is_draft, 0) = 0",
        (true, false) => "COALESCE(draft_pending, 0) = 0",
        (false, true) => "COALESCE(is_draft, 0) = 0",
        (false, false) => "1 = 1",
    };
    let from_address_expr = if has_from_addr_col {
        "COALESCE(from_address, '')"
    } else {
        "''"
    };
    let has_att_expr = if has_attachments_col {
        "COALESCE(has_attachments, 0)"
    } else {
        "0"
    };
    let msg_sql = format!(
        "SELECT id, uid, COALESCE(from_addr, ''), {from_address_expr}, COALESCE(to_json, '[]'),
                COALESCE(subject, ''), COALESCE(snippet, ''), COALESCE(text_body, ''), {has_att_expr}
         FROM messages
         WHERE account_id = ?1 AND folder_path = ?2 AND uid > ?3 AND (?4 <= 0 OR uid_validity = ?4) AND {not_pending}
         ORDER BY uid ASC"
    );
    let mut msg_vals = Vec::new();
    if let Ok(mut stmt) = db.prepare(&msg_sql) {
        if let Ok(mapped) = stmt.query_map(params![account.id, folder_id, min_since, eff_uv], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, i64>(8)?,
            ))
        }) {
            for (id, uid, from_addr, from_address, to_json, subject, snippet, text_body, has_att) in
                mapped.flatten()
            {
                let bare = if from_address.is_empty() {
                    bare_address(&from_addr)
                } else {
                    from_address
                };
                msg_vals.push(json!({
                    "id": id,
                    "uid": uid,
                    "from": from_addr,
                    "from_addr": from_addr,
                    "from_address": bare,
                    "to_json": to_json,
                    "subject": subject,
                    "snippet": snippet,
                    "textBody": text_body,
                    "text_body": text_body,
                    "has_attachments": has_att,
                }));
            }
        }
    }

    let steps: Vec<PlannedRuleStep> = if msg_vals.is_empty() {
        Vec::new()
    } else {
        let planned = planner(&Value::Array(rules_vec), &Value::Array(msg_vals));
        let trash_path = folders
            .iter()
            .find(|f| {
                matches!(
                    f.well_known
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("deleteditems" | "trash")
                )
            })
            .map(|f| f.path.clone());
        let archive_path = folders
            .iter()
            .find(|f| {
                f.well_known
                    .as_deref()
                    .is_some_and(|w| w.eq_ignore_ascii_case("archive"))
            })
            .map(|f| f.path.clone());

        planned
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|step| {
                let uid = step
                    .get("uid")
                    .and_then(Value::as_f64)
                    .map(|u| u as i64)
                    .filter(|&u| u > 0)?;
                let mark_read = step.get("markRead").and_then(Value::as_bool) == Some(true);
                let star = step.get("star").and_then(Value::as_bool) == Some(true);
                let trash = step.get("trash").and_then(Value::as_bool) == Some(true);
                let archive = step.get("archive").and_then(Value::as_bool) == Some(true) && !trash;
                let move_to_raw = step
                    .get("moveToId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let dest_folder = if trash {
                    trash_path.clone()
                } else if archive {
                    archive_path.clone()
                } else if !move_to_raw.is_empty() {
                    folders
                        .iter()
                        .find(|f| f.path == move_to_raw)
                        .or_else(|| {
                            folders
                                .iter()
                                .find(|f| f.path.eq_ignore_ascii_case(move_to_raw))
                        })
                        .map(|f| f.path.clone())
                } else {
                    None
                }
                .filter(|d| !d.is_empty() && d != folder_id && !has_imap_control_chars(d));

                if !mark_read && !star && dest_folder.is_none() {
                    return None;
                }
                let rule_id = step
                    .get("ruleId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Some(PlannedRuleStep {
                    uid,
                    rule_id,
                    mark_read,
                    star,
                    dest_folder,
                })
            })
            .collect()
    };

    if steps.is_empty() {
        if max_inbox_uid > 0 {
            for (rule_id, _) in &enabled_rules {
                let _ = db.execute(
                    "UPDATE inbox_rules SET since_uid = MAX(since_uid, ?1) WHERE account_id = ?2 AND id = ?3",
                    params![max_inbox_uid, account.id, rule_id],
                );
            }
        }
        return;
    }

    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let mut retry = ImapLoginRetry::default();
    let needs_move = steps.iter().any(|s| s.dest_folder.is_some());

    let (applied, failed_at_uid) = loop {
        let (auth_cmd, used_oauth_token) =
            match imap_auth_command_from_host(host, account, &overrides) {
                Ok(v) => v,
                Err(msg) => {
                    host.diagnostics_note("imap.rules", &msg);
                    return;
                }
            };
        let can_renew = used_oauth_token.is_some();
        let rt = match tokio_rt() {
            Ok(r) => r,
            Err(_) => return,
        };
        enum BatchOutcome {
            Done(Vec<AppliedRuleStep>, Option<i64>),
            RetryAuth(String),
            Abort(String),
        }
        let batch_res = rt.block_on(async {
            let (mut reader, mut wr, mut caps) = match connect_imap_stream(
                &account.imap_host,
                port,
                account.imap_port,
                account.imap_tls,
                is_loopback,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => return BatchOutcome::Abort(e),
            };
            let (auth_ok_line, auth_lines) =
                match authenticate_imap_session_with_caps(&mut reader, &mut wr, &auth_cmd).await {
                    Ok(v) => v,
                    Err(("auth", msg)) => return BatchOutcome::RetryAuth(msg),
                    Err((_, msg)) => return BatchOutcome::Abort(msg),
                };
            caps.extend(extract_imap_capabilities(&[auth_ok_line]));
            caps.extend(extract_imap_capabilities(&auth_lines));

            let mut tag_num = 2usize;
            let (has_move, has_uidplus) = if needs_move {
                match ensure_imap_move_or_uidplus_caps(
                    &mut reader,
                    &mut wr,
                    &mut caps,
                    &mut tag_num,
                )
                .await
                {
                    Ok(v) => v,
                    Err(msg) => return BatchOutcome::Abort(msg),
                }
            } else {
                (false, false)
            };

            let select_tag = format!("A{tag_num:03}");
            tag_num += 1;
            let select_cmd = format!(
                "{select_tag} SELECT \"{}\"\r\n",
                escape_imap_quoted(folder_id)
            );
            if wr.write_all(select_cmd.as_bytes()).await.is_err() || wr.flush().await.is_err() {
                return BatchOutcome::Abort("IMAP SELECT failed.".to_owned());
            }
            let (select_ok, select_line, select_lines) =
                match read_imap_tagged_bounded(&mut reader, &select_tag).await {
                    Ok(v) => v,
                    Err(msg) => return BatchOutcome::Abort(msg),
                };
            if !select_ok || select_line.to_ascii_uppercase().contains("[READ-ONLY]") {
                let logout_tag = format!("A{tag_num:03}");
                let _ = wr
                    .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                    .await;
                let _ = wr.flush().await;
                return BatchOutcome::Abort("INBOX could not be selected for rules.".to_owned());
            }
            if eff_uv > 0 {
                if let Some(got_uv) = extract_imap_uidvalidity(&select_lines) {
                    if got_uv != eff_uv {
                        let logout_tag = format!("A{tag_num:03}");
                        let _ = wr
                            .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                            .await;
                        let _ = wr.flush().await;
                        return BatchOutcome::Abort("INBOX UIDVALIDITY changed.".to_owned());
                    }
                }
            }

            let mut applied = Vec::new();
            let mut failed_at_uid = None;
            for step in &steps {
                let mut mark_read_ok = false;
                if step.mark_read {
                    let t = format!("A{tag_num:03}");
                    tag_num += 1;
                    let cmd = format!("{t} UID STORE {} +FLAGS.SILENT (\\Seen)\r\n", step.uid);
                    if wr.write_all(cmd.as_bytes()).await.is_err()
                        || wr.flush().await.is_err()
                        || !matches!(
                            read_imap_tagged_bounded(&mut reader, &t).await,
                            Ok((true, _, _))
                        )
                    {
                        failed_at_uid = Some(step.uid);
                        break;
                    }
                    mark_read_ok = true;
                }
                let mut star_ok = false;
                if step.star {
                    let t = format!("A{tag_num:03}");
                    tag_num += 1;
                    let cmd = format!("{t} UID STORE {} +FLAGS.SILENT (\\Flagged)\r\n", step.uid);
                    if wr.write_all(cmd.as_bytes()).await.is_err()
                        || wr.flush().await.is_err()
                        || !matches!(
                            read_imap_tagged_bounded(&mut reader, &t).await,
                            Ok((true, _, _))
                        )
                    {
                        if mark_read_ok {
                            applied.push(AppliedRuleStep {
                                uid: step.uid,
                                mark_read: true,
                                star: false,
                                moved: None,
                            });
                        }
                        failed_at_uid = Some(step.uid);
                        break;
                    }
                    star_ok = true;
                }
                let mut moved = None;
                if let Some(ref dest) = step.dest_folder {
                    match imap_uid_move_or_copy_expunge_async(
                        &mut reader,
                        &mut wr,
                        &mut tag_num,
                        step.uid,
                        dest,
                        has_move,
                        has_uidplus,
                    )
                    .await
                    {
                        ImapMoveOutcome::Moved {
                            new_uid,
                            new_uid_validity,
                        } => {
                            moved = Some((dest.clone(), new_uid, new_uid_validity));
                        }
                        _ => {
                            if mark_read_ok || star_ok {
                                applied.push(AppliedRuleStep {
                                    uid: step.uid,
                                    mark_read: mark_read_ok,
                                    star: star_ok,
                                    moved: None,
                                });
                            }
                            failed_at_uid = Some(step.uid);
                            break;
                        }
                    }
                }
                applied.push(AppliedRuleStep {
                    uid: step.uid,
                    mark_read: mark_read_ok,
                    star: star_ok,
                    moved,
                });
            }
            let logout_tag = format!("A{tag_num:03}");
            let _ = wr
                .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                .await;
            let _ = wr.flush().await;
            BatchOutcome::Done(applied, failed_at_uid)
        });

        match batch_res {
            BatchOutcome::Done(applied, failed) => break (applied, failed),
            BatchOutcome::RetryAuth(msg) if retry.on_login_rejected(can_renew) => {
                if !force_imap_oauth_retry(host, account, used_oauth_token.as_deref()) {
                    host.diagnostics_note("imap.rules", &msg);
                    return;
                }
            }
            BatchOutcome::RetryAuth(msg) | BatchOutcome::Abort(msg) => {
                host.diagnostics_note("imap.rules", &msg);
                return;
            }
        }
    };

    let failed_rule_id = failed_at_uid.and_then(|f_uid| {
        steps
            .iter()
            .find(|s| s.uid == f_uid)
            .and_then(|s| s.rule_id.as_deref())
    });
    let safe_max_uid = match failed_at_uid {
        Some(f_uid) => applied
            .iter()
            .filter(|s| s.uid < f_uid)
            .map(|s| s.uid)
            .max()
            .unwrap_or(0),
        None => max_inbox_uid,
    };

    let Ok(tx) = db.transaction() else {
        return;
    };
    let mut touched_folders = vec![folder_id.to_owned()];
    let has_starred = mcols.contains("starred");
    for step in &applied {
        if step.mark_read {
            let _ = tx.execute(
                "UPDATE messages SET unread = 0 WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4",
                params![account.id, folder_id, step.uid, eff_uv],
            );
        }
        if step.star && has_starred {
            let _ = tx.execute(
                "UPDATE messages SET starred = 1 WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4",
                params![account.id, folder_id, step.uid, eff_uv],
            );
        }
        if let Some((ref dest, new_uid, new_uv)) = step.moved {
            if new_uid > 0 {
                let dest_uv = folders
                    .iter()
                    .find(|f| f.path == *dest)
                    .map_or(0, |f| f.uid_validity);
                let final_uv = if new_uv > 0 {
                    new_uv
                } else if dest_uv > 0 {
                    dest_uv
                } else {
                    eff_uv
                };
                let _ = tx.execute(
                    "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3
                     WHERE account_id = ?4 AND folder_path = ?5 AND uid = ?6 AND uid_validity = ?7",
                    params![dest, new_uid, final_uv, account.id, folder_id, step.uid, eff_uv],
                );
            } else {
                // Server omitted COPYUID: drop the moved source row instead of leaving an
                // unreconcilable uid=0 orphan, and force the destination folder to resync.
                let del_sql = format!(
                    "DELETE FROM messages
                     WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4 AND {not_pending}"
                );
                let _ = tx.execute(&del_sql, params![account.id, folder_id, step.uid, eff_uv]);
                if table_exists(&tx, "folders") {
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
                        let _ = tx.execute(&resync_sql, params![account.id, dest]);
                    }
                }
            }
            if !touched_folders.contains(dest) {
                touched_folders.push(dest.clone());
            }
        }
    }

    if table_exists(&tx, "folders") {
        let fcols = table_columns(&tx, "folders");
        let has_total = fcols.contains("total");
        let has_unread = fcols.contains("unread");
        if has_total || has_unread {
            for fp in &touched_folders {
                let sql = format!(
                    "SELECT COUNT(*), COALESCE(SUM(CASE WHEN unread != 0 THEN 1 ELSE 0 END), 0)
                     FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending}"
                );
                if let Ok((tot, unr)) = tx.query_row(&sql, params![account.id, fp], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                }) {
                    if has_total && has_unread {
                        let _ = tx.execute(
                            "UPDATE folders SET total = ?1, unread = ?2 WHERE account_id = ?3 AND path = ?4",
                            params![tot, unr, account.id, fp],
                        );
                    } else if has_unread {
                        let _ = tx.execute(
                            "UPDATE folders SET unread = ?1 WHERE account_id = ?2 AND path = ?3",
                            params![unr, account.id, fp],
                        );
                    } else {
                        let _ = tx.execute(
                            "UPDATE folders SET total = ?1 WHERE account_id = ?2 AND path = ?3",
                            params![tot, account.id, fp],
                        );
                    }
                }
            }
        }
    }

    for (rule_id, old_since) in &enabled_rules {
        let rule_failed_at = match (failed_at_uid, failed_rule_id) {
            (Some(f_uid), Some(fr_id)) if fr_id == rule_id => Some(f_uid),
            (Some(f_uid), _)
                if steps
                    .iter()
                    .any(|s| s.uid >= f_uid && s.rule_id.as_deref() == Some(rule_id.as_str())) =>
            {
                Some(f_uid)
            }
            _ => None,
        };
        let target_uid = if let Some(f_uid) = rule_failed_at {
            safe_max_uid.min(f_uid.saturating_sub(1))
        } else if failed_at_uid.is_some() {
            safe_max_uid
        } else {
            max_inbox_uid
        };
        if target_uid > *old_since {
            let _ = tx.execute(
                "UPDATE inbox_rules SET since_uid = MAX(since_uid, ?1) WHERE account_id = ?2 AND id = ?3",
                params![target_uid, account.id, rule_id],
            );
        }
    }
    if tx.commit().is_ok() && !applied.is_empty() {
        host.emit_event(
            "mail:emailsUpdated",
            json!({ "accountId": account.id, "folderId": folder_id, "folderIds": touched_folders }),
        );
    }
}

#[derive(Clone, Default)]
pub struct IdleSignal {
    notify: Arc<tokio::sync::Notify>,
}

impl IdleSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn notify_one(&self) {
        self.notify.notify_one();
    }

    pub fn notify_waiters(&self) {
        self.notify.notify_waiters();
    }

    pub async fn notified(&self) {
        self.notify.notified().await;
    }
}

#[derive(Clone, Default)]
pub struct ImapIdleCancelHandle {
    cancelled: Arc<AtomicBool>,
    signal: IdleSignal,
}

impl ImapIdleCancelHandle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.signal.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        let notified = self.signal.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[derive(Debug, Clone)]
pub struct ImapIdleTarget {
    pub account_id: String,
    pub imap_host: String,
    pub effective_port: u16,
    pub configured_port: u16,
    pub imap_tls: bool,
    pub is_loopback: bool,
    pub is_oauth2: bool,
    pub auth_cmd: String,
    pub used_oauth_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImapIdleStopReason {
    MailArrived,
    RenewTimeout,
    Cancelled,
    Unsupported,
    AuthFailed(String),
    RateLimited(String),
    TransientError(String),
}

pub fn prepare_imap_idle_target(
    host: &mut dyn SpokeHost,
    account_id: &str,
    failed_oauth_token: Option<&str>,
) -> Result<ImapIdleTarget, (String, String)> {
    let db = open_mail_db(host.profile_dir()).map_err(|_| {
        (
            "mail_db".to_owned(),
            "Mailbox database is unavailable.".to_owned(),
        )
    })?;
    let Some(account) = account_by_id(&db, account_id) else {
        return Err(("not_found".to_owned(), "Account not found.".to_owned()));
    };
    if !crate::idle::wants_idle(
        &account.id,
        &account.imap_host,
        &account.mail_transport,
        "imap",
    ) || account.auth_error.as_deref().is_some_and(|s| !s.is_empty())
    {
        return Err((
            "ineligible".to_owned(),
            "Account is not eligible for IMAP IDLE.".to_owned(),
        ));
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let effective_port = overrides.imap_port.unwrap_or(account.imap_port);
    if account.imap_host.trim().is_empty() && overrides.imap_port.is_none() {
        return Err(("ineligible".to_owned(), "Missing IMAP host.".to_owned()));
    }
    if let Some(failed_tok) = failed_oauth_token {
        if account.auth_kind == "oauth2" && !failed_tok.is_empty() {
            force_imap_oauth_retry_with_db(host, &db, &account, failed_tok, &overrides)
                .map_err(|e| (e.code.to_owned(), e.message))?;
        }
    }
    let (auth_cmd, used_oauth_token) = imap_auth_command(host, &db, &account, &overrides)
        .map_err(|e| (e.code.to_owned(), e.message))?;
    Ok(ImapIdleTarget {
        account_id: account.id,
        imap_host: account.imap_host,
        effective_port,
        configured_port: account.imap_port,
        imap_tls: account.imap_tls,
        is_loopback,
        is_oauth2: account.auth_kind == "oauth2",
        auth_cmd,
        used_oauth_token,
    })
}

fn is_idle_wakeup_line(trimmed: &str) -> bool {
    if !trimmed.starts_with("* ") {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    upper.contains(" EXISTS") || upper.contains(" RECENT") || upper.contains(" FETCH ")
}

async fn finish_imap_idle_session(
    reader: &mut MailReader,
    wr: &mut MailWriter,
    idle_tag: &str,
    logout_tag: &str,
) {
    let close_timeout = Duration::from_millis(crate::idle::CLOSE_TIMEOUT_MS);
    if wr.write_all(b"DONE\r\n").await.is_ok() && wr.flush().await.is_ok() {
        let _ = read_imap_tagged_bounded_timeout(reader, idle_tag, close_timeout).await;
    }
    let _ = wr
        .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
        .await;
    let _ = wr.flush().await;
}

pub async fn run_imap_inbox_idle_once(
    target: &ImapIdleTarget,
    renew_ms: u64,
    cancel: &ImapIdleCancelHandle,
) -> ImapIdleStopReason {
    run_imap_inbox_idle_once_with_line_timeout(target, renew_ms, cancel, IMAP_IDLE_LINE_TIMEOUT)
        .await
}

async fn run_imap_inbox_idle_once_with_line_timeout(
    target: &ImapIdleTarget,
    renew_ms: u64,
    cancel: &ImapIdleCancelHandle,
    idle_line_timeout: Duration,
) -> ImapIdleStopReason {
    if cancel.is_cancelled() {
        return ImapIdleStopReason::Cancelled;
    }
    let connect_fut = connect_imap_stream(
        &target.imap_host,
        target.effective_port,
        target.configured_port,
        target.imap_tls,
        target.is_loopback,
    );
    let (mut reader, mut wr, mut caps) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return ImapIdleStopReason::Cancelled,
        res = connect_fut => match res {
            Ok(parts) => parts,
            Err(msg) => return ImapIdleStopReason::TransientError(msg),
        }
    };

    let auth_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return ImapIdleStopReason::Cancelled,
        res = authenticate_imap_session_with_caps(&mut reader, &mut wr, &target.auth_cmd) => res,
    };
    let (auth_ok_line, auth_untagged) = match auth_res {
        Ok(parts) => parts,
        Err((_, msg)) => return ImapIdleStopReason::AuthFailed(msg),
    };
    caps.extend(extract_imap_capabilities(&[auth_ok_line]));
    caps.extend(extract_imap_capabilities(&auth_untagged));

    let mut next_tag = 2usize;
    if !caps.iter().any(|c| c.eq_ignore_ascii_case("IDLE")) {
        let cap_tag = format!("A{next_tag:03}");
        next_tag += 1;
        let cap_write_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return ImapIdleStopReason::Cancelled,
            res = async {
                wr.write_all(format!("{cap_tag} CAPABILITY\r\n").as_bytes())
                    .await?;
                wr.flush().await
            } => res,
        };
        if cap_write_res.is_err() {
            return ImapIdleStopReason::TransientError("IMAP CAPABILITY failed.".to_owned());
        }
        let cap_read_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return ImapIdleStopReason::Cancelled,
            res = read_imap_tagged_bounded(&mut reader, &cap_tag) => res,
        };
        if let Ok((true, cap_ok_line, cap_lines)) = cap_read_res {
            caps.extend(extract_imap_capabilities(&[cap_ok_line]));
            caps.extend(extract_imap_capabilities(&cap_lines));
        }
    }
    if !caps.iter().any(|c| c.eq_ignore_ascii_case("IDLE")) {
        let logout_tag = format!("A{next_tag:03}");
        let _ = wr
            .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
            .await;
        let _ = wr.flush().await;
        return ImapIdleStopReason::Unsupported;
    }

    let sel_tag = format!("A{next_tag:03}");
    next_tag += 1;
    let sel_write_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return ImapIdleStopReason::Cancelled,
        res = async {
            wr.write_all(format!("{sel_tag} SELECT \"INBOX\"\r\n").as_bytes())
                .await?;
            wr.flush().await
        } => res,
    };
    if sel_write_res.is_err() {
        return ImapIdleStopReason::TransientError("IMAP SELECT INBOX failed.".to_owned());
    }
    let sel_read_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return ImapIdleStopReason::Cancelled,
        res = read_imap_tagged_bounded(&mut reader, &sel_tag) => res,
    };
    match sel_read_res {
        Ok((true, _, _)) => {}
        Ok((false, line, _)) => {
            let lower = line.to_ascii_lowercase();
            let logout_tag = format!("A{next_tag:03}");
            let _ = wr
                .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                .await;
            let _ = wr.flush().await;
            if lower.contains("429") || lower.contains("rate") || lower.contains("throttl") {
                return ImapIdleStopReason::RateLimited(line);
            }
            return ImapIdleStopReason::TransientError("IMAP SELECT INBOX rejected.".to_owned());
        }
        Err(msg) => return ImapIdleStopReason::TransientError(msg),
    }

    let idle_tag = format!("A{next_tag:03}");
    next_tag += 1;
    let logout_tag = format!("A{next_tag:03}");
    let idle_write_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return ImapIdleStopReason::Cancelled,
        res = async {
            wr.write_all(format!("{idle_tag} IDLE\r\n").as_bytes())
                .await?;
            wr.flush().await
        } => res,
    };
    if idle_write_res.is_err() {
        return ImapIdleStopReason::TransientError("IMAP IDLE command failed.".to_owned());
    }

    // Wait for `+ idling` continuation (or immediate tagged NO/BAD).
    for _ in 0..64 {
        if cancel.is_cancelled() {
            finish_imap_idle_session(&mut reader, &mut wr, &idle_tag, &logout_tag).await;
            return ImapIdleStopReason::Cancelled;
        }
        let mut handshake_buf = Vec::new();
        let read_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                finish_imap_idle_session(&mut reader, &mut wr, &idle_tag, &logout_tag).await;
                return ImapIdleStopReason::Cancelled;
            }
            res = read_bounded_line_bytes_timeout(
                &mut reader,
                &mut handshake_buf,
                Duration::from_secs(10),
                MAX_IMAP_PROTOCOL_LINE_BYTES,
                "IMAP IDLE handshake timed out.",
                "IMAP IDLE handshake failed.",
                "IMAP IDLE handshake exceeded line limit.",
            ) => res,
        };
        let got = match read_res {
            Ok(got) => got,
            Err(msg) => return ImapIdleStopReason::TransientError(msg),
        };
        if !got {
            return ImapIdleStopReason::TransientError("IMAP server closed connection.".to_owned());
        }
        let line = String::from_utf8_lossy(&handshake_buf);
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "+" || trimmed.starts_with("+ ") {
            break;
        }
        if trimmed.starts_with(&format!("{idle_tag} ")) {
            let _ = wr
                .write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes())
                .await;
            let _ = wr.flush().await;
            return ImapIdleStopReason::Unsupported;
        }
        if is_idle_wakeup_line(trimmed) {
            finish_imap_idle_session(&mut reader, &mut wr, &idle_tag, &logout_tag).await;
            return ImapIdleStopReason::MailArrived;
        }
    }

    let deadline = tokio::time::Instant::now() + Duration::from_millis(renew_ms.max(100));
    let mut idle_buf = Vec::new();
    let mut idle_lines = 0usize;
    loop {
        if cancel.is_cancelled() {
            finish_imap_idle_session(&mut reader, &mut wr, &idle_tag, &logout_tag).await;
            return ImapIdleStopReason::Cancelled;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                finish_imap_idle_session(&mut reader, &mut wr, &idle_tag, &logout_tag).await;
                return ImapIdleStopReason::Cancelled;
            }
            _ = tokio::time::sleep_until(deadline) => {
                finish_imap_idle_session(&mut reader, &mut wr, &idle_tag, &logout_tag).await;
                return ImapIdleStopReason::RenewTimeout;
            }
            read_res = read_bounded_line_idle(
                &mut reader,
                &mut idle_buf,
                MAX_IMAP_PROTOCOL_LINE_BYTES,
                idle_line_timeout,
            ) => {
                match read_res {
                    Ok(false) | Err(BoundedLineError::Io) => {
                        return ImapIdleStopReason::TransientError("IMAP IDLE connection closed.".to_owned());
                    }
                    Err(BoundedLineError::Timeout) => {
                        return ImapIdleStopReason::TransientError("IMAP IDLE line timed out.".to_owned());
                    }
                    Err(BoundedLineError::LineTooLong) => {
                        return ImapIdleStopReason::TransientError("IMAP IDLE line exceeded size limit.".to_owned());
                    }
                    Ok(true) => {
                        idle_lines += 1;
                        if idle_lines > MAX_IMAP_IDLE_LINES {
                            finish_imap_idle_session(&mut reader, &mut wr, &idle_tag, &logout_tag).await;
                            return ImapIdleStopReason::TransientError("IMAP IDLE exceeded line limit.".to_owned());
                        }
                        let line = String::from_utf8_lossy(&idle_buf);
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if is_idle_wakeup_line(trimmed) {
                            idle_buf.clear();
                            finish_imap_idle_session(&mut reader, &mut wr, &idle_tag, &logout_tag).await;
                            return ImapIdleStopReason::MailArrived;
                        }
                        if trimmed.starts_with(&format!("{idle_tag} ")) {
                            idle_buf.clear();
                            let _ = wr.write_all(format!("{logout_tag} LOGOUT\r\n").as_bytes()).await;
                            let _ = wr.flush().await;
                            return ImapIdleStopReason::TransientError("IMAP IDLE terminated early.".to_owned());
                        }
                        idle_buf.clear();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_well_known_folder_detects_rfc6154_and_standard_spam_names() {
        assert_eq!(
            infer_well_known_folder("MySpamFolder", "\\HasNoChildren \\Junk").as_deref(),
            Some("junkemail")
        );
        assert_eq!(
            infer_well_known_folder("CustomBulk", "\\Spam").as_deref(),
            Some("junkemail")
        );
        for name in [
            "Junk",
            "junk",
            "Spam",
            "SPAM",
            "Junk Email",
            "Junk E-mail",
            "Bulk Mail",
            "[Gmail]/Spam",
        ] {
            assert_eq!(
                infer_well_known_folder(name, "\\HasNoChildren").as_deref(),
                Some("junkemail"),
                "failed for {name}"
            );
        }
        assert_eq!(infer_well_known_folder("Junkyard", "\\HasNoChildren"), None);
    }

    #[test]
    fn extract_imap_copyuid_parses_tagged_and_untagged_responses() {
        let lines = vec![
            "* OK [COPYUID 77 10 901] Moved".to_owned(),
            "A004 OK UID MOVE completed".to_owned(),
        ];
        assert_eq!(extract_imap_copyuid(&lines), Some((77, 901)));
        let tagged_only = vec!["A004 OK [COPYUID 88 20:21 501,502] UID COPY".to_owned()];
        assert_eq!(extract_imap_copyuid(&tagged_only), Some((88, 501)));
        assert_eq!(extract_imap_copyuid(&["A004 OK UID MOVE".to_owned()]), None);
    }

    struct LocalTestHost {
        dir: std::path::PathBuf,
        secrets: HashMap<String, String>,
        events: Vec<(String, Value)>,
    }

    impl morrow_ipc_dispatcher::spoke::SpokeHost for LocalTestHost {
        fn profile_dir(&self) -> Option<&std::path::Path> {
            Some(&self.dir)
        }
        fn window(&self) -> morrow_ipc_dispatcher::Window {
            morrow_ipc_dispatcher::Window::Main
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, channel: &str, payload: Value) {
            self.events.push((channel.to_owned(), payload));
        }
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
        fn list_accounts(&self) -> Result<Value, String> {
            Ok(Value::Array(Vec::new()))
        }
        fn open_external_url(&mut self, _url: &str) -> Result<(), String> {
            Ok(())
        }
    }

    static TEST_ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    struct EnvVarGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: Option<&str>) -> Self {
            let lock = TEST_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prev = std::env::var(key).ok();
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
            Self {
                _lock: lock,
                key,
                prev,
            }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    struct TlsOverrideGuard;

    impl TlsOverrideGuard {
        fn set(port: u16, cfg: Arc<rustls::ClientConfig>) -> Self {
            let mut guard = TEST_TLS_OVERRIDE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some((port, cfg));
            Self
        }
    }

    impl Drop for TlsOverrideGuard {
        fn drop(&mut self) {
            let mut guard = TEST_TLS_OVERRIDE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = None;
        }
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

    fn make_test_tls_configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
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
        (srv_cfg, cli_cfg)
    }

    fn init_test_mail_db(dir: &std::path::Path) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                email TEXT,
                username TEXT,
                profile TEXT,
                imap_host TEXT,
                imap_port INTEGER,
                imap_tls INTEGER,
                smtp_host TEXT,
                smtp_port INTEGER,
                smtp_tls INTEGER,
                delimiter TEXT,
                auth_error TEXT,
                created_at INTEGER,
                display_name TEXT,
                label TEXT,
                auth_kind TEXT,
                mail_transport TEXT,
                gmail_generation INTEGER
            );
            CREATE TABLE folders (
                account_id TEXT NOT NULL,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                well_known TEXT,
                provider_id TEXT,
                uid_validity INTEGER,
                unread INTEGER DEFAULT 0,
                total INTEGER DEFAULT 0,
                synced_at INTEGER,
                PRIMARY KEY (account_id, path)
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0,
                uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '',
                rfc_message_id TEXT,
                in_reply_to TEXT,
                subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]',
                bcc_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL,
                date_source TEXT,
                list_sort_ts INTEGER NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0,
                starred INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0,
                html_body TEXT,
                text_body TEXT,
                attachments_json TEXT NOT NULL DEFAULT '[]',
                body_complete INTEGER NOT NULL DEFAULT 1,
                body_warning TEXT,
                draft_pending INTEGER NOT NULL DEFAULT 0,
                from_display_name TEXT,
                from_address TEXT,
                gmail_id TEXT,
                has_body INTEGER
            );
            CREATE TABLE blobs (
                id TEXT PRIMARY KEY,
                filename TEXT,
                mime TEXT,
                data BLOB NOT NULL
            );",
        )
        .unwrap();
        db
    }

    fn read_http_req_raw(stream: &mut std::net::TcpStream) -> (String, String) {
        use std::io::Read as _;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = stream.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                return (String::new(), String::new());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut tmp).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body =
            String::from_utf8_lossy(&buf[header_end..buf.len().min(header_end + content_len)])
                .to_string();
        (head, body)
    }

    fn write_http_json_raw(stream: &mut std::net::TcpStream, status: u16, json_body: &str) {
        use std::io::Write as _;
        let reason = match status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            429 => "Too Many Requests",
            503 => "Service Unavailable",
            _ => "Status",
        };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
            json_body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }

    #[test]
    fn list_from_network_reports_sync_error_when_cache_nonempty_and_omits_premature_accounts_updated(
    ) {
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", None);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w1hf1-err-swallow-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db = init_test_mail_db(&dir);
        db.execute_batch(
            "INSERT INTO accounts VALUES ('acct-err','u@example.test','u@example.test','custom','127.0.0.1',1,0,'127.0.0.1',1,0,'/',NULL,1000,'U',NULL,'password','imap',0);
             INSERT INTO folders VALUES ('acct-err','INBOX','Inbox','inbox',NULL,1,1,1,900);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread)
             VALUES ('m-cached','acct-err','INBOX',1,1,'thr-1','Cached Subject','Snip','s@example.test','2026-12-09T00:00:00Z',1000,1);"
        )
        .unwrap();
        drop(db);

        let closed_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute(
                "UPDATE accounts SET imap_port = ?1 WHERE id = 'acct-err'",
                [i64::from(closed_port)],
            )
            .unwrap();
        }

        let mut secrets = HashMap::new();
        secrets.insert("acct-err".to_owned(), "pw".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);
        let reply = list_from_network(
            &mut host,
            &json!({ "accountId": "acct-err", "folderId": "INBOX", "limit": 20, "offset": 0 }),
        );
        assert_eq!(reply["value"]["success"], true);
        assert_eq!(reply["value"]["data"]["total"], 1);
        assert_eq!(reply["value"]["data"]["sync"]["state"], "error");
        assert!(
            reply["value"]["data"]["sync"]["lastError"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "expected non-empty sync.lastError, got {reply}"
        );
        assert!(
            !host
                .events
                .iter()
                .any(|(ch, _)| ch == "mail:accountsUpdated"),
            "transport::list_from_network must not emit mail:accountsUpdated prematurely"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smtp_587_and_imap_143_starttls_upgrade_and_fail_closed_without_downgrade() {
        use std::io::{BufRead as _, Write as _};
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", None);
        let (srv_cfg, cli_cfg) = make_test_tls_configs();
        let rt = tokio_rt().unwrap();

        // 1. SMTP port 587 STARTTLS upgrade + AUTH PLAIN over TLS
        let smtp_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        let tls_completed = Arc::new(AtomicBool::new(false));
        let tls_flag = Arc::clone(&tls_completed);
        let srv_cfg_smtp = Arc::clone(&srv_cfg);
        let smtp_srv = std::thread::spawn(move || {
            let (mut tcp, _) = smtp_listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            tcp.write_all(b"220 smtp.example.test ESMTP\r\n").unwrap();
            tcp.flush().unwrap();
            let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
            let mut line = String::new();
            rdr.read_line(&mut line).unwrap();
            assert!(line.starts_with("EHLO "));
            tcp.write_all(b"250-smtp.example.test\r\n250-STARTTLS\r\n250 AUTH PLAIN\r\n")
                .unwrap();
            tcp.flush().unwrap();
            line.clear();
            rdr.read_line(&mut line).unwrap();
            assert_eq!(line, "STARTTLS\r\n");
            tcp.write_all(b"220 2.0.0 Ready to start TLS\r\n").unwrap();
            tcp.flush().unwrap();
            drop(rdr);

            let mut tls_conn = rustls::ServerConnection::new(srv_cfg_smtp).unwrap();
            while tls_conn.is_handshaking() {
                tls_conn.complete_io(&mut tcp).unwrap();
            }
            tls_flag.store(true, Ordering::SeqCst);
            let mut tls_stream = rustls::StreamOwned::new(tls_conn, tcp);
            let mut tls_rdr = std::io::BufReader::new(&mut tls_stream);
            line.clear();
            tls_rdr.read_line(&mut line).unwrap();
            assert!(line.starts_with("EHLO "));
            tls_rdr
                .get_mut()
                .write_all(b"250-smtp.example.test\r\n250 AUTH PLAIN\r\n")
                .unwrap();
            tls_rdr.get_mut().flush().unwrap();
            line.clear();
            tls_rdr.read_line(&mut line).unwrap();
            assert!(line.starts_with("AUTH PLAIN "));
            tls_rdr.get_mut().write_all(b"235 2.7.0 OK\r\n").unwrap();
            tls_rdr.get_mut().flush().unwrap();
            line.clear();
            let _ = tls_rdr.read_line(&mut line);
            let _ = tls_rdr.get_mut().write_all(b"221 Bye\r\n");
            let _ = tls_rdr.get_mut().flush();
        });
        {
            let _tls_guard = TlsOverrideGuard::set(smtp_port, Arc::clone(&cli_cfg));
            let res = rt.block_on(smtp_verify(
                "imap.source.example.test",
                smtp_port,
                587,
                true,
                true,
                "u@example.test",
                "pw",
            ));
            assert!(res.is_ok(), "SMTP 587 STARTTLS failed: {res:?}");
            assert!(tls_completed.load(Ordering::SeqCst));
        }
        smtp_srv.join().unwrap();

        // 2. SMTP 587 fail-closed when STARTTLS rejected -> never sends AUTH in plaintext
        let bad_smtp = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let bad_smtp_port = bad_smtp.local_addr().unwrap().port();
        let saw_plaintext_auth = Arc::new(AtomicBool::new(false));
        let auth_flag = Arc::clone(&saw_plaintext_auth);
        let bad_smtp_srv = std::thread::spawn(move || {
            let (mut tcp, _) = bad_smtp.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            tcp.write_all(b"220 smtp.example.test ESMTP\r\n").unwrap();
            tcp.flush().unwrap();
            let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
            let mut line = String::new();
            rdr.read_line(&mut line).unwrap();
            tcp.write_all(b"250 AUTH PLAIN\r\n").unwrap();
            tcp.flush().unwrap();
            line.clear();
            if rdr.read_line(&mut line).unwrap_or(0) > 0 {
                if line.to_ascii_uppercase().contains("STARTTLS") {
                    let _ = tcp.write_all(b"502 STARTTLS disabled\r\n");
                    let _ = tcp.flush();
                } else if line.to_ascii_uppercase().contains("AUTH") {
                    auth_flag.store(true, Ordering::SeqCst);
                }
                line.clear();
                if rdr.read_line(&mut line).unwrap_or(0) > 0
                    && line.to_ascii_uppercase().contains("AUTH")
                {
                    auth_flag.store(true, Ordering::SeqCst);
                }
            }
        });
        {
            let _tls_guard = TlsOverrideGuard::set(bad_smtp_port, Arc::clone(&cli_cfg));
            let res = rt.block_on(smtp_verify(
                "imap.source.example.test",
                bad_smtp_port,
                587,
                true,
                true,
                "u@example.test",
                "pw",
            ));
            assert!(res.is_err(), "expected STARTTLS refusal to abort");
            assert!(
                !saw_plaintext_auth.load(Ordering::SeqCst),
                "SMTP must never send AUTH over plaintext after STARTTLS failure"
            );
        }
        bad_smtp_srv.join().unwrap();

        // 3. Mismatched TLS SAN hostname on SMTP 587 STARTTLS aborts cleanly
        let mismatch_smtp =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mismatch_port = mismatch_smtp.local_addr().unwrap().port();
        let srv_cfg_mismatch = Arc::clone(&srv_cfg);
        let mismatch_srv = std::thread::spawn(move || {
            let (mut tcp, _) = mismatch_smtp.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let _ = tcp.write_all(b"220 smtp.example.test ESMTP\r\n");
            let _ = tcp.flush();
            let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
            let mut line = String::new();
            let _ = rdr.read_line(&mut line);
            let _ = tcp.write_all(b"250 STARTTLS\r\n");
            let _ = tcp.flush();
            line.clear();
            let _ = rdr.read_line(&mut line);
            let _ = tcp.write_all(b"220 Go ahead\r\n");
            let _ = tcp.flush();
            drop(rdr);
            let mut tls_conn = rustls::ServerConnection::new(srv_cfg_mismatch).unwrap();
            while tls_conn.is_handshaking() {
                if tls_conn.complete_io(&mut tcp).is_err() {
                    break;
                }
            }
        });
        {
            let _tls_guard = TlsOverrideGuard::set(mismatch_port, Arc::clone(&cli_cfg));
            let res = rt.block_on(smtp_verify(
                "wrong.host.example.test",
                mismatch_port,
                587,
                true,
                true,
                "u@example.test",
                "pw",
            ));
            assert!(res.is_err(), "mismatched SAN cert must reject STARTTLS");
        }
        mismatch_srv.join().unwrap();

        // 4. IMAP port 143 STARTTLS + escape_imap_quoted on backslash & double-quote password
        let imap_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let observed_login = Arc::new(Mutex::new(String::new()));
        let observed_login_srv = Arc::clone(&observed_login);
        let srv_cfg_imap = Arc::clone(&srv_cfg);
        let imap_srv = std::thread::spawn(move || {
            let (mut tcp, _) = imap_listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            tcp.write_all(b"* OK [CAPABILITY IMAP4rev1 STARTTLS] ready\r\n")
                .unwrap();
            tcp.flush().unwrap();
            let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
            let mut line = String::new();
            rdr.read_line(&mut line).unwrap();
            let starttls_tag = line.split_whitespace().next().unwrap_or("S002").to_owned();
            assert!(line.contains("STARTTLS"), "expected STARTTLS, got {line:?}");
            tcp.write_all(format!("{starttls_tag} OK Begin TLS negotiation\r\n").as_bytes())
                .unwrap();
            tcp.flush().unwrap();
            drop(rdr);

            let mut tls_conn = rustls::ServerConnection::new(srv_cfg_imap).unwrap();
            while tls_conn.is_handshaking() {
                tls_conn.complete_io(&mut tcp).unwrap();
            }
            let mut tls_stream = rustls::StreamOwned::new(tls_conn, tcp);
            let mut tls_rdr = std::io::BufReader::new(&mut tls_stream);
            // Read S003 CAPABILITY after STARTTLS, then A001 LOGIN, LIST, LOGOUT
            for _ in 0..5 {
                line.clear();
                if tls_rdr.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let cmd_tag = line.split_whitespace().next().unwrap_or("A001").to_owned();
                if line.contains("CAPABILITY") {
                    tls_rdr
                        .get_mut()
                        .write_all(
                            format!(
                                "* CAPABILITY IMAP4rev1 AUTH=PLAIN\r\n{cmd_tag} OK CAPABILITY\r\n"
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                } else if line.contains("LOGIN ") {
                    *observed_login_srv.lock().unwrap() = line.trim().to_owned();
                    tls_rdr
                        .get_mut()
                        .write_all(
                            format!("* CAPABILITY IMAP4rev1\r\n{cmd_tag} OK LOGIN\r\n").as_bytes(),
                        )
                        .unwrap();
                } else if line.contains("LIST \"\" \"\"") {
                    tls_rdr
                        .get_mut()
                        .write_all(
                            format!("* LIST (\\Noselect) \"/\" \"\"\r\n{cmd_tag} OK LIST\r\n")
                                .as_bytes(),
                        )
                        .unwrap();
                } else if line.contains("LIST \"\" \"*\"") {
                    tls_rdr
                        .get_mut()
                        .write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{cmd_tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        )
                        .unwrap();
                } else if line.contains("LOGOUT") {
                    let _ = tls_rdr
                        .get_mut()
                        .write_all(format!("* BYE\r\n{cmd_tag} OK LOGOUT\r\n").as_bytes());
                    let _ = tls_rdr.get_mut().flush();
                    break;
                } else {
                    let _ = tls_rdr
                        .get_mut()
                        .write_all(format!("{cmd_tag} OK\r\n").as_bytes());
                }
                let _ = tls_rdr.get_mut().flush();
            }
        });
        {
            let _tls_guard = TlsOverrideGuard::set(imap_port, Arc::clone(&cli_cfg));
            let res = rt.block_on(imap_verify_and_list(
                "imap.source.example.test",
                imap_port,
                143,
                true,
                true,
                "u@example.test",
                r#"p\a"s"#,
            ));
            assert!(res.is_ok(), "IMAP 143 STARTTLS failed: {res:?}");
            let (delim, folders) = res.unwrap();
            assert_eq!(delim, "/");
            assert!(folders.iter().any(|f| f.0 == "INBOX"));
            assert_eq!(
                observed_login.lock().unwrap().as_str(),
                r#"A001 LOGIN "u@example.test" "p\\a\"s""#
            );
        }
        imap_srv.join().unwrap();

        // 5. IMAP 143 fail-closed when server rejects STARTTLS -> never sends LOGIN in plaintext
        let bad_imap = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let bad_imap_port = bad_imap.local_addr().unwrap().port();
        let saw_plain_login = Arc::new(AtomicBool::new(false));
        let login_flag = Arc::clone(&saw_plain_login);
        let bad_imap_srv = std::thread::spawn(move || {
            let (mut tcp, _) = bad_imap.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let _ = tcp.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
            let _ = tcp.flush();
            let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
            let mut line = String::new();
            if rdr.read_line(&mut line).unwrap_or(0) > 0 {
                if line.contains("STARTTLS") {
                    let _ = tcp.write_all(b"A001 NO STARTTLS unsupported\r\n");
                    let _ = tcp.flush();
                } else if line.contains("LOGIN") {
                    login_flag.store(true, Ordering::SeqCst);
                }
                line.clear();
                if rdr.read_line(&mut line).unwrap_or(0) > 0 && line.contains("LOGIN") {
                    login_flag.store(true, Ordering::SeqCst);
                }
            }
        });
        {
            let _tls_guard = TlsOverrideGuard::set(bad_imap_port, cli_cfg);
            let res = rt.block_on(imap_verify_and_list(
                "imap.source.example.test",
                bad_imap_port,
                143,
                true,
                true,
                "u@example.test",
                "secret",
            ));
            assert!(res.is_err(), "IMAP 143 must abort on STARTTLS rejection");
            assert!(
                !saw_plain_login.load(Ordering::SeqCst),
                "IMAP must never send LOGIN over plaintext after STARTTLS failure"
            );
        }
        bad_imap_srv.join().unwrap();
    }

    #[test]
    fn send_mail_assembles_rfc2047_2231_multipart_attachments_and_files_sent_locally() {
        use std::io::{BufRead as _, Write as _};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w2s1-attach-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let smtp_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        let captured_mime = Arc::new(Mutex::new(String::new()));
        let captured_ref = Arc::clone(&captured_mime);
        let smtp_srv = std::thread::spawn(move || {
            let (mut tcp, _) = smtp_listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            tcp.write_all(b"220 localhost ESMTP\r\n").unwrap();
            tcp.flush().unwrap();
            let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
            let mut line = String::new();
            let mut in_data = false;
            let mut data_buf = String::new();
            loop {
                line.clear();
                if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if in_data {
                    if line == ".\r\n" {
                        in_data = false;
                        *captured_ref.lock().unwrap() = data_buf.clone();
                        tcp.write_all(b"250 2.0.0 Ok: queued as smtp-msg-1\r\n")
                            .unwrap();
                        tcp.flush().unwrap();
                    } else {
                        data_buf.push_str(&line);
                    }
                    continue;
                }
                let upper = line.to_ascii_uppercase();
                if upper.starts_with("EHLO") {
                    tcp.write_all(b"250-localhost\r\n250 AUTH PLAIN\r\n")
                        .unwrap();
                } else if upper.starts_with("AUTH") {
                    tcp.write_all(b"235 Authentication successful\r\n").unwrap();
                } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                    tcp.write_all(b"250 Ok\r\n").unwrap();
                } else if upper.starts_with("DATA") {
                    in_data = true;
                    tcp.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                        .unwrap();
                } else if upper.starts_with("QUIT") {
                    tcp.write_all(b"221 Bye\r\n").unwrap();
                    tcp.flush().unwrap();
                    break;
                } else {
                    tcp.write_all(b"250 Ok\r\n").unwrap();
                }
                tcp.flush().unwrap();
            }
        });

        let cfg = json!({ "smtpPort": smtp_port }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let db = init_test_mail_db(&dir);
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, label, auth_kind, mail_transport, gmail_generation)
             VALUES ('acct-attach','sender@example.test','sender@example.test','custom','127.0.0.1',1,0,'127.0.0.1',?1,0,'/',NULL,1000,'Leo',NULL,'password','imap',0)",
            [i64::from(smtp_port)],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-attach','Sent','Sent','sentitems')",
            [],
        )
        .unwrap();
        let pdf_bytes: Vec<u8> = (0..180u8).collect();
        db.execute(
            "INSERT INTO blobs (id, filename, mime, data) VALUES ('blob-1', '報表 2026.pdf', 'application/pdf', ?1)",
            [pdf_bytes.as_slice()],
        )
        .unwrap();
        drop(db);

        let mut secrets = HashMap::new();
        secrets.insert("acct-attach".to_owned(), "smtp-pass".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // Missing attachment blob fails validation pre-send without touching SMTP server
        let bad_reply = send_mail(
            &mut host,
            &json!({
                "requestId": "req-missing-blob",
                "accountId": "acct-attach",
                "to": ["dest@example.test"],
                "subject": "Missing blob",
                "text": "hello",
                "attachments": [{ "storageUrl": "local:does-not-exist", "filename": "x.txt", "mime": "text/plain" }]
            }),
        );
        assert_eq!(bad_reply["value"]["success"], false);

        // Valid attachment send
        let reply = send_mail(
            &mut host,
            &json!({
                "requestId": "req-attach-1",
                "accountId": "acct-attach",
                "to": ["dest@example.test"],
                "cc": ["cc@example.test"],
                "subject": "測試附件",
                "text": "Plain text body",
                "body": "<p>HTML body</p>",
                "attachments": [{ "storageUrl": "local:blob-1", "filename": "報表 2026.pdf", "mime": "application/pdf" }]
            }),
        );
        assert_eq!(reply["value"]["success"], true, "send_mail failed: {reply}");
        smtp_srv.join().unwrap();

        let mime = captured_mime.lock().unwrap().clone();
        assert!(mime.contains("multipart/mixed"));
        assert!(mime.contains("multipart/alternative"));
        assert!(mime.contains("Content-Transfer-Encoding: base64"));
        assert!(mime.contains("filename*=UTF-8''"));
        assert!(mime.contains("=?UTF-8?B?"));
        let b64_line = mime
            .lines()
            .find(|l| {
                l.len() == 76
                    && l.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
            })
            .expect("expected 76-char wrapped base64 attachment lines");
        assert_eq!(b64_line.len(), 76);

        // Same requestId with different attachment content is rejected by OutboxJournal digest mismatch
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute("UPDATE blobs SET data = X'010203' WHERE id = 'blob-1'", [])
                .unwrap();
        }
        let replay_conflict = send_mail(
            &mut host,
            &json!({
                "requestId": "req-attach-1",
                "accountId": "acct-attach",
                "to": ["dest@example.test"],
                "cc": ["cc@example.test"],
                "subject": "測試附件",
                "text": "Plain text body",
                "body": "<p>HTML body</p>",
                "attachments": [{ "storageUrl": "local:blob-1", "filename": "報表 2026.pdf", "mime": "application/pdf" }]
            }),
        );
        assert_eq!(replay_conflict["value"]["success"], false);

        // Sent message filed locally retains html_body, has_attachments = 1, and attachments_json
        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        let row: (i64, String, String) = db
            .query_row(
                "SELECT has_attachments, COALESCE(html_body,''), attachments_json FROM messages WHERE account_id = 'acct-attach' AND folder_path = 'Sent'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row.0, 1);
        assert!(row.1.contains("<p>HTML body</p>"));
        assert!(row.2.contains("blob-1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_mail_splits_comma_multi_recipients_and_rejects_invalid_addresses_before_smtp() {
        use std::io::{BufRead as _, Write as _};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w1-c1-smtp-rcpt-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let smtp_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        let smtp_connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let smtp_conn_ref = Arc::clone(&smtp_connections);
        let captured_rcpts = Arc::new(Mutex::new(Vec::<String>::new()));
        let rcpts_ref = Arc::clone(&captured_rcpts);
        let captured_mime = Arc::new(Mutex::new(String::new()));
        let mime_ref = Arc::clone(&captured_mime);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);

        let smtp_srv = std::thread::spawn(move || {
            smtp_listener.set_nonblocking(true).unwrap();
            while !stop_ref.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = smtp_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                smtp_conn_ref.fetch_add(1, Ordering::SeqCst);
                tcp.set_nonblocking(false).unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                tcp.write_all(b"220 localhost ESMTP\r\n").unwrap();
                tcp.flush().unwrap();
                let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
                let mut line = String::new();
                let mut in_data = false;
                let mut data_buf = String::new();
                loop {
                    line.clear();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if in_data {
                        if line == ".\r\n" {
                            in_data = false;
                            *mime_ref.lock().unwrap() = data_buf.clone();
                            tcp.write_all(b"250 2.0.0 Ok: queued as smtp-w1-c1\r\n")
                                .unwrap();
                            tcp.flush().unwrap();
                        } else {
                            data_buf.push_str(&line);
                        }
                        continue;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let upper = trimmed.to_ascii_uppercase();
                    if upper.starts_with("EHLO") {
                        tcp.write_all(b"250-localhost\r\n250 AUTH PLAIN\r\n")
                            .unwrap();
                    } else if upper.starts_with("AUTH") {
                        tcp.write_all(b"235 Authentication successful\r\n").unwrap();
                    } else if upper.starts_with("RCPT TO:") {
                        rcpts_ref
                            .lock()
                            .unwrap()
                            .push(trimmed[8..].trim().to_owned());
                        tcp.write_all(b"250 Ok\r\n").unwrap();
                    } else if upper.starts_with("MAIL FROM:") {
                        tcp.write_all(b"250 Ok\r\n").unwrap();
                    } else if upper == "DATA" {
                        in_data = true;
                        tcp.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                            .unwrap();
                    } else if upper == "QUIT" {
                        tcp.write_all(b"221 Bye\r\n").unwrap();
                        tcp.flush().unwrap();
                        break;
                    } else {
                        tcp.write_all(b"250 Ok\r\n").unwrap();
                    }
                    tcp.flush().unwrap();
                }
            }
        });

        let cfg = json!({ "smtpPort": smtp_port }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let db = init_test_mail_db(&dir);
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, label, auth_kind, mail_transport, gmail_generation)
             VALUES ('acct-rcpt','sender@example.test','sender@example.test','custom','127.0.0.1',1,0,'127.0.0.1',?1,0,'/',NULL,1000,'Leo',NULL,'password','imap',0)",
            [i64::from(smtp_port)],
        )
        .unwrap();
        db.execute(
            "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-rcpt','Sent','Sent','sentitems')",
            [],
        )
        .unwrap();
        drop(db);

        let mut secrets = HashMap::new();
        secrets.insert("acct-rcpt".to_owned(), "smtp-pass".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // 1. Invalid recipient addresses (including mixed valid + invalid and injection attempts)
        // must fail closed BEFORE opening any SMTP connection or writing outbox intents.
        for (req_id, payload) in [
            (
                "bad-cc",
                json!({
                    "requestId": "req-bad-cc",
                    "accountId": "acct-rcpt",
                    "to": "alice@client.test",
                    "cc": "not-an-email",
                    "subject": "Invalid Cc",
                    "text": "Should fail"
                }),
            ),
            (
                "bad-multi",
                json!({
                    "requestId": "req-bad-multi",
                    "accountId": "acct-rcpt",
                    "to": "alice@client.test, not-an-email",
                    "subject": "Invalid To token",
                    "text": "Should fail"
                }),
            ),
            (
                "bad-unclosed-quote",
                json!({
                    "requestId": "req-bad-quote",
                    "accountId": "acct-rcpt",
                    "to": "\"Doe, Jane <jane@example.com>",
                    "subject": "Unclosed quote",
                    "text": "Should fail"
                }),
            ),
            (
                "bad-two-angles",
                json!({
                    "requestId": "req-bad-two-angles",
                    "accountId": "acct-rcpt",
                    "to": "Alice <alice@example.com> Bob <bob@example.com>",
                    "subject": "Missing comma",
                    "text": "Should fail"
                }),
            ),
            (
                "bad-crlf",
                json!({
                    "requestId": "req-bad-crlf",
                    "accountId": "acct-rcpt",
                    "to": "alice@example.com\r\nRCPT TO:<evil@attacker.test>",
                    "subject": "CRLF injection",
                    "text": "Should fail"
                }),
            ),
        ] {
            let reply = send_mail(&mut host, &payload);
            assert_eq!(
                reply["value"]["success"], false,
                "{req_id} must fail closed: {reply}"
            );
            assert_eq!(reply["value"]["error"]["code"], "invalid", "{req_id}");
        }
        assert_eq!(
            smtp_connections.load(Ordering::SeqCst),
            0,
            "invalid recipients must never initiate SMTP connection"
        );
        assert!(
            !dir.join("mail-writes.morrowj1").exists(),
            "invalid recipients must fail before OutboxJournal append"
        );

        // 2. Comma- and semicolon-separated multi-recipients with quoted commas, escaped quotes,
        // nested display angles, Cc, Bcc, and trailing comma must emit every RCPT TO and valid MIME.
        let ok_reply = send_mail(
            &mut host,
            &json!({
                "requestId": "req-multi-ok",
                "accountId": "acct-rcpt",
                "to": "\"Doe, Jane\" <jane@example.com>, bob@example.com, replyto-alice@client.test,",
                "cc": "\"Doe, \\\"J\\\"\" <jdoe@example.com>; Team <Ops> <ops@example.com>",
                "bcc": "hidden@example.com, bob@example.com",
                "subject": "Multi RCPT",
                "text": "Hello multi",
                "body": "<p>Hello multi</p>"
            }),
        );
        assert_eq!(
            ok_reply["value"]["success"], true,
            "multi-recipient send failed: {ok_reply}"
        );
        assert_eq!(smtp_connections.load(Ordering::SeqCst), 1);

        stop.store(true, Ordering::SeqCst);
        smtp_srv.join().unwrap();

        let rcpts = captured_rcpts.lock().unwrap().clone();
        assert_eq!(
            rcpts,
            vec![
                "<jane@example.com>",
                "<bob@example.com>",
                "<replyto-alice@client.test>",
                "<jdoe@example.com>",
                "<ops@example.com>",
                "<hidden@example.com>",
            ]
        );

        let mime = captured_mime.lock().unwrap().clone();
        assert!(
            mime.contains("To: \"Doe, Jane\" <jane@example.com>, bob@example.com, replyto-alice@client.test\r\n"),
            "unexpected To header in MIME:\n{mime}"
        );
        assert!(
            mime.contains(
                "Cc: \"Doe, \\\"J\\\"\" <jdoe@example.com>, \"Team <Ops>\" <ops@example.com>\r\n"
            ),
            "unexpected Cc header in MIME:\n{mime}"
        );
        assert!(
            !mime.contains("hidden@example.com"),
            "BCC address must never leak into RFC 5322 headers"
        );

        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        let (to_json, cc_json, bcc_json): (String, String, String) = db
            .query_row(
                "SELECT to_json, cc_json, bcc_json FROM messages WHERE account_id = 'acct-rcpt' AND folder_path = 'Sent'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        let to_saved: Value = serde_json::from_str(&to_json).unwrap();
        let cc_saved: Value = serde_json::from_str(&cc_json).unwrap();
        let bcc_saved: Value = serde_json::from_str(&bcc_json).unwrap();
        assert_eq!(
            to_saved,
            json!([
                "\"Doe, Jane\" <jane@example.com>",
                "bob@example.com",
                "replyto-alice@client.test"
            ])
        );
        assert_eq!(
            cc_saved,
            json!([
                "\"Doe, \\\"J\\\"\" <jdoe@example.com>",
                "\"Team <Ops>\" <ops@example.com>"
            ])
        );
        assert_eq!(bcc_saved, json!(["hidden@example.com", "bob@example.com"]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_oauth_preserves_refresh_token_and_fails_on_initial_empty_refresh_token() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w2s1-oauth-rt-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let _db = init_test_mail_db(&dir);
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"sec"}}"#,
        )
        .unwrap();

        let oauth_srv_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = oauth_srv_listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            oauth_srv_listener.set_nonblocking(true).unwrap();
            while !stop_ref.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = oauth_srv_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let (head, _) = read_http_req_raw(&mut tcp);
                if head.starts_with("POST /token") {
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"access_token":"at-new","expires_in":3600,"token_type":"Bearer","scope":"https://mail.google.com/ openid email profile"}"#,
                    );
                } else if head.contains("/userinfo") {
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"email":"reauth@gmail.com","name":"Reauth User"}"#,
                    );
                } else if head.contains("/profile") {
                    write_http_json_raw(&mut tcp, 200, r#"{"emailAddress":"reauth@gmail.com"}"#);
                } else if head.contains("/labels") {
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"labels":[{"id":"INBOX","name":"INBOX","messagesUnread":0,"messagesTotal":0}]}"#,
                    );
                } else {
                    write_http_json_raw(&mut tcp, 200, "{}");
                }
            }
        });

        let cfg = json!({
            "tokenPort": port,
            "apiPort": port,
            "gmailPort": port,
            "authCode": "code-no-rt"
        })
        .to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        set_online(true);

        // 1. Initial connection with empty refresh_token must error and persist nothing
        let first = connect_oauth_account(&mut host, "google", None, false);
        assert_eq!(first["value"]["success"], false, "expected error: {first}");
        assert!(host.secrets.is_empty());

        // 2. Reconnect with existing Keychain refresh_token preserves old refresh_token
        let existing_acct = "acct-reauth";
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, label, auth_kind, mail_transport, gmail_generation)
                 VALUES (?1,'reauth@gmail.com','reauth@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/','needs_auth',1000,'Reauth User',NULL,'oauth2','gmail_api',0)",
                [existing_acct],
            )
            .unwrap();
        }
        let prev_blob = StoredGrantBlob {
            provider: "google".to_owned(),
            purpose: "imap".to_owned(),
            refresh_token: "orig-rt-123".to_owned(),
            access_token: "old-at".to_owned(),
            expires_at: 1,
            expires_at_ms: 1,
            granted_scopes: "https://mail.google.com/ openid email profile".to_owned(),
            requested_scopes: "https://mail.google.com/ openid email profile".to_owned(),
            google_client_id: Some("123.apps.googleusercontent.com".to_owned()),
        };
        host.secrets.insert(
            existing_acct.to_owned(),
            serde_json::to_string(&prev_blob).unwrap(),
        );
        let reconnect = connect_oauth_account(&mut host, "google", Some(existing_acct), false);
        assert_eq!(
            reconnect["value"]["success"], true,
            "reconnect must preserve refresh_token: {reconnect}"
        );
        let saved: StoredGrantBlob =
            serde_json::from_str(host.secrets.get(existing_acct).unwrap()).unwrap();
        assert_eq!(saved.refresh_token, "orig-rt-123");
        assert_eq!(saved.access_token, "at-new");

        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        let auth_err: Option<String> = db
            .query_row(
                "SELECT auth_error FROM accounts WHERE id = ?1",
                [existing_acct],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(auth_err, None, "re-auth must clear accounts.auth_error");

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gmail_api_reconnect_succeeds_with_pending_actions_while_imap_migration_conflicts() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-gmail-reconnect-deadlock-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let db = init_test_mail_db(&dir);
            db.execute_batch(
                "CREATE TABLE mail_actions (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL,
                    message_id TEXT NOT NULL,
                    generation INTEGER NOT NULL DEFAULT 1,
                    intent_json TEXT NOT NULL,
                    phase TEXT NOT NULL,
                    receipt TEXT
                 );
                 CREATE TABLE gmail_messages (
                    account_id TEXT,
                    provider_id TEXT,
                    local_uid INTEGER,
                    labels_json TEXT
                 );
                 INSERT INTO accounts (
                    id, email, username, profile, imap_host, imap_port, imap_tls,
                    smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at,
                    display_name, label, auth_kind, mail_transport, gmail_generation
                 ) VALUES
                    ('acct-gmail-api', 'api@gmail.com', 'api@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', 'needs_auth', 1000, 'API User', NULL, 'oauth2', 'gmail_api', 42),
                    ('acct-gmail-imap', 'imap@gmail.com', 'imap@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', 'needs_auth', 1001, 'IMAP User', NULL, 'oauth2', 'imap', 0);
                 INSERT INTO messages (
                    id, account_id, folder_path, uid, uid_validity, thread_id, subject,
                    from_addr, date_iso, list_sort_ts, is_draft, draft_pending, gmail_id
                 ) VALUES
                    ('m-draft', 'acct-gmail-api', 'Drafts', 10, 42, 't-draft', 'Draft', 'api@gmail.com', '2026-12-10T00:00:00Z', 100, 1, 1, 'gd-1');
                 INSERT INTO mail_actions (id, account_id, message_id, generation, intent_json, phase, receipt) VALUES
                    ('api-acc', 'acct-gmail-api', 'm-1', 1, '{\"kind\":\"read\",\"unread\":0}', 'accepted', NULL),
                    ('api-unk', 'acct-gmail-api', 'm-2', 1, '{\"kind\":\"star\",\"starred\":1}', 'closed', 'unknown'),
                    ('api-sup', 'acct-gmail-api', 'm-3', 1, '{\"kind\":\"remove\",\"destPath\":\"Trash\"}', 'closed', 'superseded'),
                    ('imap-acc', 'acct-gmail-imap', 'm-4', 1, '{\"kind\":\"read\",\"unread\":0}', 'accepted', NULL);",
            )
            .unwrap();
        }
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"sec"}}"#,
        )
        .unwrap();

        let oauth_srv_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = oauth_srv_listener.local_addr().unwrap().port();
        let use_imap_profile = Arc::new(AtomicBool::new(false));
        let use_imap_ref = Arc::clone(&use_imap_profile);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            oauth_srv_listener.set_nonblocking(true).unwrap();
            while !stop_ref.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = oauth_srv_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let (head, _) = read_http_req_raw(&mut tcp);
                let email = if use_imap_ref.load(Ordering::SeqCst) {
                    "imap@gmail.com"
                } else {
                    "api@gmail.com"
                };
                if head.starts_with("POST /token") {
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"access_token":"at-reconnected","refresh_token":"rt-reconnected","expires_in":3600,"token_type":"Bearer","scope":"openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic"}"#,
                    );
                } else if head.contains("/userinfo") {
                    let body = json!({ "email": email, "name": "Test User" }).to_string();
                    write_http_json_raw(&mut tcp, 200, &body);
                } else if head.contains("/profile") {
                    let body = json!({ "emailAddress": email }).to_string();
                    write_http_json_raw(&mut tcp, 200, &body);
                } else if head.contains("/labels") {
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"labels":[{"id":"INBOX","name":"INBOX","messagesUnread":0,"messagesTotal":0}]}"#,
                    );
                } else {
                    write_http_json_raw(&mut tcp, 200, "{}");
                }
            }
        });

        let cfg = json!({
            "tokenPort": port,
            "apiPort": port,
            "gmailPort": port,
            "authCode": "code-reconnect"
        })
        .to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        set_online(true);

        let prev_blob = StoredGrantBlob {
            provider: "google".to_owned(),
            purpose: "imap".to_owned(),
            refresh_token: "rt-expired".to_owned(),
            access_token: "at-expired".to_owned(),
            expires_at: 1,
            expires_at_ms: 1,
            granted_scopes: "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic".to_owned(),
            requested_scopes: "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic".to_owned(),
            google_client_id: Some("123.apps.googleusercontent.com".to_owned()),
        };
        host.secrets.insert(
            "acct-gmail-api".to_owned(),
            serde_json::to_string(&prev_blob).unwrap(),
        );

        // 1. Existing gmail_api reconnect (explicit expectedAccountId) succeeds despite pending/unknown/superseded mail_actions.
        let reconnect = connect_oauth_account(&mut host, "google", Some("acct-gmail-api"), false);
        assert_eq!(
            reconnect["value"]["success"], true,
            "gmail_api reconnect must not deadlock on pending mail_actions: {reconnect}"
        );
        let saved: StoredGrantBlob =
            serde_json::from_str(host.secrets.get("acct-gmail-api").unwrap()).unwrap();
        assert_eq!(saved.access_token, "at-reconnected");
        assert_eq!(saved.refresh_token, "rt-reconnected");

        // 2. Existing gmail_api reconnect via email match (expectedAccountId=None) and mail:migrateGmail also succeed.
        let implicit_reconnect = connect_oauth_account(&mut host, "google", None, false);
        assert_eq!(
            implicit_reconnect["value"]["success"], true,
            "gmail_api email-matched reconnect must succeed: {implicit_reconnect}"
        );
        let reauth = migrate_gmail(
            &mut host,
            &json!({ "accountId": "acct-gmail-api", "confirmed": true }),
        );
        assert_eq!(
            reauth["value"]["success"], true,
            "gmail_api migrate_gmail reauth must succeed: {reauth}"
        );

        // Preserves existing gmail_generation and pending Gmail draft identity on same-transport reconnect.
        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        let (auth_err, gen): (Option<String>, Option<i64>) = db
            .query_row(
                "SELECT auth_error, gmail_generation FROM accounts WHERE id = 'acct-gmail-api'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(auth_err, None);
        assert_eq!(gen, Some(42));
        let draft_gid: Option<String> = db
            .query_row(
                "SELECT gmail_id FROM messages WHERE id = 'm-draft'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(draft_gid.as_deref(), Some("gd-1"));
        drop(db);

        // 3. Legacy IMAP Gmail migration still fails with conflict when pending mail_actions exist.
        use_imap_profile.store(true, Ordering::SeqCst);
        let mig_blocked = migrate_gmail(
            &mut host,
            &json!({ "accountId": "acct-gmail-imap", "confirmed": true }),
        );
        assert_eq!(mig_blocked["value"]["success"], false);
        assert_eq!(mig_blocked["value"]["error"]["code"], "conflict");
        assert_eq!(
            mig_blocked["value"]["error"]["message"],
            "Finish or resolve pending mail actions before migrating Gmail."
        );

        // Also guard post-OAuth migration attempt via connect_oauth_account(..., true) on IMAP Gmail.
        let direct_mig_blocked =
            connect_oauth_account(&mut host, "google", Some("acct-gmail-imap"), true);
        assert_eq!(direct_mig_blocked["value"]["success"], false);
        assert_eq!(direct_mig_blocked["value"]["error"]["code"], "conflict");
        assert_eq!(
            direct_mig_blocked["value"]["error"]["message"],
            "Finish or resolve pending mail actions before migrating Gmail."
        );

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oauth_refresh_single_flight_and_error_classification_updates_auth_error() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w2s1-singleflight-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db = init_test_mail_db(&dir);
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, label, auth_kind, mail_transport, gmail_generation)
             VALUES ('acct-sf','sf@example.test','sf@example.test','outlook','127.0.0.1',993,1,'127.0.0.1',587,1,'/',NULL,1000,'SF',NULL,'oauth2','imap',0)",
            [],
        )
        .unwrap();
        drop(db);

        struct SharedHost {
            dir: std::path::PathBuf,
            secrets: Arc<Mutex<HashMap<String, String>>>,
        }
        impl morrow_ipc_dispatcher::spoke::SpokeHost for SharedHost {
            fn profile_dir(&self) -> Option<&std::path::Path> {
                Some(&self.dir)
            }
            fn window(&self) -> morrow_ipc_dispatcher::Window {
                morrow_ipc_dispatcher::Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _ch: &str, _payload: Value) {}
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
            fn list_accounts(&self) -> Result<Value, String> {
                Ok(Value::Array(Vec::new()))
            }
            fn open_external_url(&mut self, _url: &str) -> Result<(), String> {
                Ok(())
            }
        }

        // Phase 1: 4 concurrent threads refresh -> only 1 HTTP /token hit
        let token_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let token_port = token_listener.local_addr().unwrap().port();
        let mode = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let token_hits = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let mode_ref = Arc::clone(&mode);
        let hits_ref = Arc::clone(&token_hits);
        let stop_ref = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            token_listener.set_nonblocking(true).unwrap();
            while !stop_ref.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = token_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let (_, _) = read_http_req_raw(&mut tcp);
                match mode_ref.load(Ordering::SeqCst) {
                    0 => {
                        hits_ref.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(40));
                        write_http_json_raw(
                            &mut tcp,
                            200,
                            r#"{"access_token":"at-fresh-1","refresh_token":"rt-rotated-1","expires_in":3600}"#,
                        );
                    }
                    1 => {
                        write_http_json_raw(
                            &mut tcp,
                            503,
                            r#"{"error":"temporarily_unavailable"}"#,
                        );
                    }
                    _ => {
                        write_http_json_raw(&mut tcp, 400, r#"{"error":"invalid_grant"}"#);
                    }
                }
            }
        });

        let secrets = Arc::new(Mutex::new(HashMap::new()));
        let key = "acct-sf:imap".to_owned();
        let initial_blob = StoredGrantBlob {
            provider: "microsoft".to_owned(),
            purpose: "imap".to_owned(),
            refresh_token: "rt-initial".to_owned(),
            access_token: "at-stale".to_owned(),
            expires_at: 1,
            expires_at_ms: 1,
            granted_scopes: "https://outlook.office.com/IMAP.AccessAsUser.All offline_access"
                .to_owned(),
            requested_scopes: "https://outlook.office.com/IMAP.AccessAsUser.All offline_access"
                .to_owned(),
            google_client_id: None,
        };
        secrets
            .lock()
            .unwrap()
            .insert(key.clone(), serde_json::to_string(&initial_blob).unwrap());

        let overrides = TestLoopbackEndpoints {
            token_port: Some(token_port),
            now_ms: Some(1_000_000),
            ..Default::default()
        };
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let d = dir.clone();
            let s = Arc::clone(&secrets);
            let k = key.clone();
            let b = initial_blob.clone();
            let o = overrides.clone();
            let br = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let db = rusqlite::Connection::open(d.join("mail.sqlite")).unwrap();
                let mut h = SharedHost { dir: d, secrets: s };
                let account = account_by_id(&db, "acct-sf").unwrap();
                br.wait();
                let res =
                    ensure_fresh_oauth_token_with_session(&mut h, &db, &account, &k, &b, &o, None);
                res.unwrap().access_token
            }));
        }
        for handle in handles {
            assert_eq!(handle.join().unwrap(), "at-fresh-1");
        }
        assert_eq!(
            token_hits.load(Ordering::SeqCst),
            1,
            "4 concurrent refreshes must execute single-flight HTTP /token call"
        );
        let saved: StoredGrantBlob =
            serde_json::from_str(secrets.lock().unwrap().get(&key).unwrap()).unwrap();
        assert_eq!(saved.refresh_token, "rt-rotated-1");

        // Phase 2: 503 temporary outage -> provider_unavailable, auth_error stays NULL
        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        let mut host = SharedHost {
            dir: dir.clone(),
            secrets: Arc::clone(&secrets),
        };
        let account = account_by_id(&db, "acct-sf").unwrap();
        let expired_blob = StoredGrantBlob {
            access_token: "at-fresh-1".to_owned(),
            refresh_token: "rt-rotated-1".to_owned(),
            expires_at_ms: 1,
            ..initial_blob.clone()
        };
        host.write_secret(&key, &serde_json::to_string(&expired_blob).unwrap())
            .unwrap();
        mode.store(1, Ordering::SeqCst);
        let err_503 = ensure_fresh_oauth_token_with_session(
            &mut host,
            &db,
            &account,
            &key,
            &expired_blob,
            &overrides,
            None,
        )
        .err()
        .expect("expected oauth error");
        assert_eq!(err_503["value"]["error"]["code"], "provider_unavailable");
        let auth_err: Option<String> = db
            .query_row(
                "SELECT auth_error FROM accounts WHERE id = 'acct-sf'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(auth_err, None);

        // Phase 3: 400 invalid_grant -> needs_auth, writes accounts.auth_error
        mode.store(2, Ordering::SeqCst);
        let err_ig = ensure_fresh_oauth_token_with_session(
            &mut host,
            &db,
            &account,
            &key,
            &expired_blob,
            &overrides,
            None,
        )
        .err()
        .expect("expected oauth error");
        assert_eq!(err_ig["value"]["error"]["code"], "needs_auth");
        let auth_err: Option<String> = db
            .query_row(
                "SELECT auth_error FROM accounts WHERE id = 'acct-sf'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(auth_err.is_some());

        // Phase 4: subsequent successful refresh clears accounts.auth_error
        mode.store(0, Ordering::SeqCst);
        let recovered = ensure_fresh_oauth_token_with_session(
            &mut host,
            &db,
            &account,
            &key,
            &expired_blob,
            &overrides,
            None,
        );
        assert!(recovered.is_ok());
        let auth_err_after: Option<String> = db
            .query_row(
                "SELECT auth_error FROM accounts WHERE id = 'acct-sf'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(auth_err_after, None);

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn outlook_xoauth2_lists_folders_rfc6154_and_reconciles_on_sync_and_select_failure() {
        use std::io::{BufRead as _, Write as _};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w2s1-outlook-list-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let _db = init_test_mail_db(&dir);

        let token_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let token_port = token_listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_tok = Arc::clone(&stop);
        let id_token = format!(
            "eyJhbGciOiJub25lIn0.{}.sig",
            URL_SAFE_NO_PAD.encode(br#"{"email":"outlook@contoso.test","name":"Outlook User"}"#)
        );
        let tok_srv = std::thread::spawn(move || {
            token_listener.set_nonblocking(true).unwrap();
            while !stop_tok.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = token_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let (head, req_body) = read_http_req_raw(&mut tcp);
                if head.starts_with("POST /token") {
                    let is_bundle = req_body.contains("ms-bundle-code")
                        || req_body.contains("MailboxSettings.ReadWrite");
                    let body = if is_bundle {
                        json!({
                            "access_token": "ms-bundle-at-1",
                            "refresh_token": "ms-bundle-rt-1",
                            "expires_in": 3600,
                            "scope": "MailboxSettings.ReadWrite Calendars.ReadWrite Mail.ReadWrite offline_access openid profile email",
                            "id_token": id_token
                        })
                    } else {
                        json!({
                            "access_token": "ms-at-1",
                            "refresh_token": "ms-rt-1",
                            "expires_in": 3600,
                            "scope": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access openid profile email",
                            "id_token": id_token
                        })
                    }
                    .to_string();
                    write_http_json_raw(&mut tcp, 200, &body);
                } else {
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"mail":"outlook@contoso.test","userPrincipalName":"outlook@contoso.test","displayName":"Outlook User"}"#,
                    );
                }
            }
        });

        let imap_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let sync_phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sync_phase_srv = Arc::clone(&sync_phase);
        let stop_imap = Arc::clone(&stop);
        let imap_srv = std::thread::spawn(move || {
            imap_listener.set_nonblocking(true).unwrap();
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let _ = tcp.write_all(b"* OK Microsoft Exchange IMAP4 ready\r\n");
                let _ = tcp.flush();
                let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tag = line.split_whitespace().next().unwrap_or("A001").to_owned();
                    let upper = line.to_ascii_uppercase();
                    if upper.contains("AUTHENTICATE XOAUTH2") {
                        let _ = tcp.write_all(
                            format!(
                                "* CAPABILITY IMAP4rev1\r\n{tag} OK AUTHENTICATE completed\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.contains("LIST \"\" \"\"") {
                        let _ = tcp.write_all(
                            format!("* LIST (\\Noselect) \"/\" \"\"\r\n{tag} OK LIST\r\n")
                                .as_bytes(),
                        );
                    } else if upper.contains("LIST \"\" \"*\"") {
                        let phase = sync_phase_srv.load(Ordering::SeqCst);
                        if phase == 0 {
                            let _ = tcp.write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                                     * LIST (\\Sent \\HasNoChildren) \"/\" \"Sent Items\"\r\n\
                                     * LIST (\\HasNoChildren) \"/\" \"Deleted Items\"\r\n\
                                     * LIST (\\HasNoChildren) \"/\" \"Junk Email\"\r\n\
                                     * LIST (\\Noselect) \"/\" \"NoSelectRoot\"\r\n\
                                     * LIST (\\HasNoChildren) \"/\" \"Custom/Work\"\r\n\
                                     {tag} OK LIST completed\r\n"
                                )
                                .as_bytes(),
                            );
                        } else if phase == 1 {
                            let _ = tcp.write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                                     * LIST (\\HasNoChildren) \"/\" \"Projects\"\r\n\
                                     * LIST (\\HasNoChildren) \"/\" \"Custom/Work\"\r\n\
                                     {tag} OK LIST completed\r\n"
                                )
                                .as_bytes(),
                            );
                        } else {
                            let _ = tcp.write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                                     {tag} OK LIST completed\r\n"
                                )
                                .as_bytes(),
                            );
                        }
                    } else if upper.contains("SELECT ") {
                        if upper.contains("\"CUSTOM/WORK\"")
                            && sync_phase_srv.load(Ordering::SeqCst) == 2
                        {
                            let _ = tcp.write_all(
                                format!("{tag} NO Mailbox does not exist\r\n").as_bytes(),
                            );
                        } else {
                            let _ = tcp.write_all(
                                format!("* 0 EXISTS\r\n* OK [UIDVALIDITY 10]\r\n{tag} OK [READ-WRITE] SELECT completed\r\n").as_bytes(),
                            );
                        }
                    } else if upper.contains("UID SEARCH") {
                        let _ =
                            tcp.write_all(format!("* SEARCH\r\n{tag} OK SEARCH\r\n").as_bytes());
                    } else if upper.contains("LOGOUT") {
                        let _ = tcp.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = tcp.flush();
                        break;
                    } else {
                        let _ = tcp.write_all(format!("{tag} OK\r\n").as_bytes());
                    }
                    let _ = tcp.flush();
                }
            }
        });

        let cfg = json!({
            "microsoftTokenPort": token_port,
            "graphPort": token_port,
            "apiPort": token_port,
            "imapPort": imap_port,
            "authCode": "ms-code",
            "secondAuthCode": "ms-bundle-code",
            "nowMs": 1_000_000
        })
        .to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets: HashMap::new(),
            events: Vec::new(),
        };
        set_online(true);

        // 1. connect_oauth_account runs real IMAP LIST and maps Exchange/RFC6154 folders
        let res = connect_oauth_account(&mut host, "microsoft", None, false);
        assert_eq!(
            res["value"]["success"], true,
            "outlook connect failed: {res}"
        );
        let acct_id = res["value"]["data"]["id"].as_str().unwrap().to_owned();

        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        let folders = folders_for(&db, &acct_id);
        assert!(folders
            .iter()
            .any(|f| f.path == "Deleted Items" && f.well_known.as_deref() == Some("deleteditems")));
        assert!(folders
            .iter()
            .any(|f| f.path == "Junk Email" && f.well_known.as_deref() == Some("junkemail")));
        assert!(folders
            .iter()
            .any(|f| f.path == "Sent Items" && f.well_known.as_deref() == Some("sentitems")));
        assert!(folders.iter().any(|f| f.path == "Custom/Work"));
        assert!(
            !folders.iter().any(|f| f.path == "NoSelectRoot"),
            "\\Noselect must be excluded"
        );
        drop(db);

        // 2. sync INBOX reconciles new folder ("Projects")
        sync_phase.store(1, Ordering::SeqCst);
        let list_inbox = list_from_network(
            &mut host,
            &json!({ "accountId": acct_id, "folderId": "INBOX", "limit": 20, "offset": 0 }),
        );
        assert_eq!(list_inbox["value"]["success"], true, "{list_inbox}");
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            let folders = folders_for(&db, &acct_id);
            assert!(
                folders.iter().any(|f| f.path == "Projects"),
                "expected Projects folder after INBOX LIST sync"
            );
        }

        // 3. SELECT failure on deleted Custom/Work triggers LIST reconcile and reports sync error
        sync_phase.store(2, Ordering::SeqCst);
        let list_deleted = list_from_network(
            &mut host,
            &json!({ "accountId": acct_id, "folderId": "Custom/Work", "limit": 20, "offset": 0 }),
        );
        assert_eq!(list_deleted["value"]["success"], false);
        assert_eq!(list_deleted["value"]["error"]["code"], "sync");
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            let folders = folders_for(&db, &acct_id);
            assert!(
                !folders.iter().any(|f| f.path == "Custom/Work"),
                "deleted folder should be removed on SELECT failure reconcile"
            );
        }

        stop.store(true, Ordering::SeqCst);
        tok_srv.join().unwrap();
        imap_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gmail_401_and_imap_xoauth2_auth_failure_persist_and_clear_auth_error() {
        use std::io::{BufRead as _, Write as _};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w2s1-sync-auth-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"sec"}}"#,
        )
        .unwrap();

        let http_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        let gmail_mode = Arc::new(std::sync::atomic::AtomicUsize::new(0)); // 0 => always 401, 1 => 200
        let token_hits = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let gmail_mode_srv = Arc::clone(&gmail_mode);
        let hits_srv = Arc::clone(&token_hits);
        let stop_http = Arc::clone(&stop);
        let http_srv = std::thread::spawn(move || {
            http_listener.set_nonblocking(true).unwrap();
            while !stop_http.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = http_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let (head, _) = read_http_req_raw(&mut tcp);
                if head.starts_with("POST /token") {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"access_token":"at-refreshed","expires_in":3600}"#,
                    );
                } else if gmail_mode_srv.load(Ordering::SeqCst) == 0 {
                    write_http_json_raw(&mut tcp, 401, r#"{"error":{"code":401}}"#);
                } else if head.contains("/labels") {
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"labels":[{"id":"INBOX","name":"INBOX","messagesUnread":0,"messagesTotal":0}]}"#,
                    );
                } else {
                    write_http_json_raw(&mut tcp, 200, r#"{"messages":[]}"#);
                }
            }
        });

        let imap_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_mode = Arc::new(std::sync::atomic::AtomicUsize::new(0)); // 0 => AUTH NO, 1 => OK
        let imap_mode_srv = Arc::clone(&imap_mode);
        let stop_imap = Arc::clone(&stop);
        let imap_srv = std::thread::spawn(move || {
            imap_listener.set_nonblocking(true).unwrap();
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let _ = tcp.write_all(b"* OK ready\r\n");
                let _ = tcp.flush();
                let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tag = line.split_whitespace().next().unwrap_or("A001").to_owned();
                    let upper = line.to_ascii_uppercase();
                    if upper.contains("AUTHENTICATE XOAUTH2") {
                        if imap_mode_srv.load(Ordering::SeqCst) == 0 {
                            let _ = tcp.write_all(
                                format!("{tag} NO Authentication failed\r\n").as_bytes(),
                            );
                            let _ = tcp.flush();
                            break;
                        } else {
                            let _ = tcp.write_all(
                                format!("* CAPABILITY IMAP4rev1\r\n{tag} OK AUTH\r\n").as_bytes(),
                            );
                        }
                    } else if upper.contains("SELECT ") {
                        let _ = tcp.write_all(format!("* 0 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n{tag} OK [READ-WRITE] SELECT\r\n").as_bytes());
                    } else if upper.contains("UID SEARCH") {
                        let _ =
                            tcp.write_all(format!("* SEARCH\r\n{tag} OK SEARCH\r\n").as_bytes());
                    } else if upper.contains("LIST \"\" \"*\"") {
                        let _ = tcp.write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.contains("LOGOUT") {
                        let _ = tcp.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = tcp.flush();
                        break;
                    } else {
                        let _ = tcp.write_all(format!("{tag} OK\r\n").as_bytes());
                    }
                    let _ = tcp.flush();
                }
            }
        });

        let db = init_test_mail_db(&dir);
        db.execute_batch(&format!(
            "INSERT INTO accounts VALUES ('acct-g401','g@gmail.com','g@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',NULL,1000,'G',NULL,'oauth2','gmail_api',0);
             INSERT INTO folders VALUES ('acct-g401','INBOX','Inbox','inbox','INBOX',1,0,0,NULL);
             INSERT INTO accounts VALUES ('acct-m401','m@contoso.test','m@contoso.test','outlook','127.0.0.1',{imap_port},0,'127.0.0.1',587,0,'/',NULL,1000,'M',NULL,'oauth2','imap',0);
             INSERT INTO folders VALUES ('acct-m401','INBOX','Inbox','inbox',NULL,1,0,0,NULL);"
        ))
        .unwrap();
        drop(db);

        let cfg = json!({
            "tokenPort": http_port,
            "microsoftTokenPort": http_port,
            "gmailPort": http_port,
            "apiPort": http_port,
            "imapPort": imap_port,
            "nowMs": 1_000_000
        })
        .to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let mut secrets = HashMap::new();
        secrets.insert(
            "acct-g401".to_owned(),
            serde_json::to_string(&StoredGrantBlob {
                provider: "google".to_owned(),
                purpose: "bundle".to_owned(),
                refresh_token: "g-rt".to_owned(),
                access_token: "g-at-stale".to_owned(),
                expires_at: 9_999_999_999,
                expires_at_ms: 9_999_999_999,
                granted_scopes: "https://mail.google.com/".to_owned(),
                requested_scopes: "https://mail.google.com/".to_owned(),
                google_client_id: Some("123.apps.googleusercontent.com".to_owned()),
            })
            .unwrap(),
        );
        secrets.insert(
            "acct-m401".to_owned(),
            serde_json::to_string(&StoredGrantBlob {
                provider: "microsoft".to_owned(),
                purpose: "imap".to_owned(),
                refresh_token: "m-rt".to_owned(),
                access_token: "m-at-stale".to_owned(),
                expires_at: 9_999_999_999,
                expires_at_ms: 9_999_999_999,
                granted_scopes: "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access".to_owned(),
                requested_scopes: "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access".to_owned(),
                google_client_id: None,
            })
            .unwrap(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // 1. Gmail 401 -> 1x force refresh -> still 401 -> needs_auth + writes auth_error
        let g_err = list_from_network(
            &mut host,
            &json!({ "accountId": "acct-g401", "folderId": "INBOX", "limit": 20, "offset": 0 }),
        );
        assert_eq!(g_err["value"]["success"], false);
        assert_eq!(g_err["value"]["error"]["code"], "needs_auth");
        assert_eq!(token_hits.load(Ordering::SeqCst), 1);
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            let ae: Option<String> = db
                .query_row(
                    "SELECT auth_error FROM accounts WHERE id = 'acct-g401'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(ae.is_some());
        }

        // Recovery clears auth_error = NULL
        gmail_mode.store(1, Ordering::SeqCst);
        let g_ok = list_from_network(
            &mut host,
            &json!({ "accountId": "acct-g401", "folderId": "INBOX", "limit": 20, "offset": 0 }),
        );
        assert_eq!(g_ok["value"]["success"], true);
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            let ae: Option<String> = db
                .query_row(
                    "SELECT auth_error FROM accounts WHERE id = 'acct-g401'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ae, None);
        }

        // 2. IMAP XOAUTH2 rejection -> retry -> still rejected -> needs_auth + sets auth_error; success clears it
        let m_err = list_from_network(
            &mut host,
            &json!({ "accountId": "acct-m401", "folderId": "INBOX", "limit": 20, "offset": 0 }),
        );
        assert_eq!(m_err["value"]["success"], false);
        assert_eq!(m_err["value"]["error"]["code"], "needs_auth");
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            let ae: Option<String> = db
                .query_row(
                    "SELECT auth_error FROM accounts WHERE id = 'acct-m401'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(ae.is_some());
        }

        imap_mode.store(1, Ordering::SeqCst);
        let m_ok = list_from_network(
            &mut host,
            &json!({ "accountId": "acct-m401", "folderId": "INBOX", "limit": 20, "offset": 0 }),
        );
        assert_eq!(m_ok["value"]["success"], true, "m_ok failed: {m_ok}");
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            let ae: Option<String> = db
                .query_row(
                    "SELECT auth_error FROM accounts WHERE id = 'acct-m401'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ae, None);
        }

        stop.store(true, Ordering::SeqCst);
        http_srv.join().unwrap();
        imap_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_s1_remote_action_publish_reconcile_guards_and_ms_bundle_refresh() {
        use std::io::{BufRead as _, Read as _, Write as _};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w3s1-engine-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();

        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT,
                username TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER,
                smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER,
                auth_kind TEXT, mail_transport TEXT, created_at INTEGER, auth_error TEXT
            );
            CREATE TABLE folders (
                account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT,
                total INTEGER DEFAULT 0, unread INTEGER DEFAULT 0, uid_validity INTEGER DEFAULT 1, synced_at INTEGER DEFAULT 0
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0,
                thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT,
                subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL DEFAULT '',
                list_sort_ts INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 1,
                starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                text_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1, gmail_id TEXT
            );
            CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT);
            CREATE TABLE mail_actions (
                id TEXT PRIMARY KEY, batch_id TEXT NOT NULL, message_id TEXT NOT NULL,
                account_id TEXT NOT NULL, generation INTEGER NOT NULL,
                intent_json TEXT NOT NULL, prior_json TEXT NOT NULL, prior_row_json TEXT,
                source_json TEXT NOT NULL, phase TEXT NOT NULL, receipt TEXT, error TEXT,
                undo_op_id TEXT, created_at INTEGER NOT NULL
            );
            INSERT INTO accounts VALUES (
                'im-1', 'u@ex.test', 'IMAP', 'custom', 'U', 'u@ex.test',
                '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, 'password', 'imap', 100, NULL
            );
            INSERT INTO accounts VALUES (
                'g-1', 'g@ex.test', 'Gmail', 'gmail', 'G', 'g@ex.test',
                'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 'oauth2', 'gmail_api', 100, NULL
            );
            INSERT INTO accounts VALUES (
                'ms-1', 'ms@ex.test', 'Outlook', 'outlook', 'MS', 'ms@ex.test',
                'outlook.office365.com', 993, 1, 'smtp.office365.com', 587, 1, 'oauth2', 'imap', 100, NULL
            );
            INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
                ('im-1', 'INBOX', 'Inbox', 'inbox', ''),
                ('im-1', 'Archive', 'Archive', 'archive', ''),
                ('g-1', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                ('g-1', 'Trash', 'Trash', 'deleteditems', 'TRASH');
            INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, unread, starred, gmail_id) VALUES
                ('im-1:10', 'im-1', 'INBOX', 10, 1, 't1', 'Keep Unread', 0, 1, NULL),
                ('im-1:11', 'im-1', 'Archive', 11, 1, 't2', 'Moved Offline', 1, 0, NULL),
                ('g-1:gm1', 'g-1', 'INBOX', 100, 1, 'tg1', 'Gmail Read', 0, 0, 'gm1'),
                ('g-1:gm2', 'g-1', 'Trash', 101, 1, 'tg2', 'Gmail Trash', 1, 0, 'gm2');
            INSERT INTO gmail_messages VALUES
                ('g-1', 'gm1', 1, '[\"INBOX\"]'),
                ('g-1', 'gm2', 2, '[\"TRASH\"]');
            INSERT INTO mail_actions VALUES
                ('a-im-read', 'b1', 'im-1:10', 'im-1', 1, '{\"kind\":\"read\",\"unread\":0}', '{\"unread\":1}', NULL, '{\"folderPath\":\"INBOX\",\"uid\":10,\"uidValidity\":1}', 'accepted', NULL, NULL, NULL, 1),
                ('a-im-move', 'b1', 'im-1:11', 'im-1', 1, '{\"kind\":\"remove\",\"destPath\":\"Archive\"}', '{\"folderPath\":\"INBOX\",\"uid\":11,\"uidValidity\":1}', NULL, '{\"folderPath\":\"INBOX\",\"uid\":11,\"uidValidity\":1}', 'accepted', NULL, NULL, NULL, 2),
                ('a-g-read', 'b2', 'g-1:gm1', 'g-1', 1, '{\"kind\":\"read\",\"unread\":0}', '{\"unread\":1}', NULL, '{\"folderPath\":\"INBOX\",\"uid\":100,\"uidValidity\":1}', 'accepted', NULL, NULL, NULL, 3),
                ('a-g-move', 'b2', 'g-1:gm2', 'g-1', 1, '{\"kind\":\"remove\",\"destPath\":\"Trash\"}', '{\"folderPath\":\"INBOX\",\"uid\":101,\"uidValidity\":1}', NULL, '{\"folderPath\":\"INBOX\",\"uid\":101,\"uidValidity\":1}', 'accepted', NULL, NULL, NULL, 4);",
        )
        .unwrap();

        // 1. Reconcile IMAP INBOX & Archive with stale server state -> pending read & move are protected!
        let mut db_mut = db;
        let stale_imap_rows = vec![
            OwnedImapRow {
                id: "im-1:10".into(),
                uid: 10,
                uid_validity: 1,
                thread_id: "t1".into(),
                rfc_id: None,
                in_reply_to: None,
                subject: "Keep Unread".into(),
                snippet: String::new(),
                from_addr: "a@x".into(),
                bare_from: "a@x".into(),
                from_display_name: String::new(),
                to_json: "[]".into(),
                cc_json: "[]".into(),
                recipient_headers_json: "{\"replyTo\":[]}".into(),
                date_iso: "2026-12-09T00:00:00Z".into(),
                list_sort_ts: 1,
                unread: true, // server still says unread!
                starred: false,
                is_draft: false,
                text_body: String::new(),
                html_body: None,
                has_attachments: false,
                attachments_json: "[]".into(),
                body_complete: true,
                list_unsubscribe_json: None,
                decoded_attachments: Vec::new(),
            },
            OwnedImapRow {
                id: "im-1:11".into(),
                uid: 11,
                uid_validity: 1,
                thread_id: "t2".into(),
                rfc_id: None,
                in_reply_to: None,
                subject: "Moved Offline".into(),
                snippet: String::new(),
                from_addr: "a@x".into(),
                bare_from: "a@x".into(),
                from_display_name: String::new(),
                to_json: "[]".into(),
                cc_json: "[]".into(),
                recipient_headers_json: "{\"replyTo\":[]}".into(),
                date_iso: "2026-12-09T00:00:00Z".into(),
                list_sort_ts: 2,
                unread: true,
                starred: false,
                is_draft: false,
                text_body: String::new(),
                html_body: None,
                has_attachments: false,
                attachments_json: "[]".into(),
                body_complete: true,
                list_unsubscribe_json: None,
                decoded_attachments: Vec::new(),
            },
        ];
        let all_uids: HashSet<i64> = [10, 11].into_iter().collect();
        reconcile_imap_folder_sync(
            &mut db_mut,
            "im-1",
            "INBOX",
            2,
            1,
            1,
            true,
            &all_uids,
            &stale_imap_rows,
            1000,
        )
        .unwrap();
        // Sync Archive when server has 0 messages -> im-1:11 must NOT be deleted!
        reconcile_imap_folder_sync(
            &mut db_mut,
            "im-1",
            "Archive",
            0,
            1,
            1,
            true,
            &HashSet::new(),
            &[],
            1000,
        )
        .unwrap();
        let inbox_count: i64 = db_mut
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'im-1' AND folder_path = 'INBOX'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let unread_10: i64 = db_mut
            .query_row(
                "SELECT unread FROM messages WHERE id = 'im-1:10'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let folder_11: String = db_mut
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'im-1:11'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_count, 1, "im-1:11 must not resurrect in INBOX");
        assert_eq!(unread_10, 0, "pending read state must be preserved");
        assert_eq!(
            folder_11, "Archive",
            "pending move in Archive must not be deleted"
        );

        // 2. Reconcile Gmail INBOX & Trash with stale server labels -> pending read & move are protected!
        let g_listed: HashSet<String> = ["gm1".into(), "gm2".into()].into_iter().collect();
        let g_msgs = vec![
            SyncedMessage {
                id: "g-1:gm1",
                account_id: "g-1",
                folder_path: "INBOX",
                uid: 100,
                uid_validity: 1,
                thread_id: "tg1",
                rfc_message_id: None,
                in_reply_to: None,
                subject: "Gmail Read",
                snippet: "",
                from_addr: "a@x",
                from_address: "a@x",
                from_display_name: "",
                to_json: "[]",
                cc_json: "[]",
                recipient_headers_json: "{\"replyTo\":[]}",
                date_iso: "2026-12-09T00:00:00Z",
                list_sort_ts: 1,
                unread: true, // stale server UNREAD
                is_draft: false,
                text_body: None,
                html_body: None,
                has_attachments: false,
                attachments_json: None,
                body_complete: true,
                gmail_id: Some("gm1"),
                list_unsubscribe_json: None,
            },
            SyncedMessage {
                id: "g-1:gm2",
                account_id: "g-1",
                folder_path: "INBOX",
                uid: 101,
                uid_validity: 1,
                thread_id: "tg2",
                rfc_message_id: None,
                in_reply_to: None,
                subject: "Gmail Trash",
                snippet: "",
                from_addr: "a@x",
                from_address: "a@x",
                from_display_name: "",
                to_json: "[]",
                cc_json: "[]",
                recipient_headers_json: "{\"replyTo\":[]}",
                date_iso: "2026-12-09T00:00:00Z",
                list_sort_ts: 2,
                unread: true,
                is_draft: false,
                text_body: None,
                html_body: None,
                has_attachments: false,
                attachments_json: None,
                body_complete: true,
                gmail_id: Some("gm2"),
                list_unsubscribe_json: None,
            },
        ];
        reconcile_gmail_folder_sync(
            &mut db_mut,
            "g-1",
            "INBOX",
            "INBOX",
            false,
            true,
            &g_listed,
            &[],
            &[
                ("gm1".into(), "[\"INBOX\",\"UNREAD\"]".into()),
                ("gm2".into(), "[\"INBOX\"]".into()),
            ],
            &g_msgs,
        )
        .unwrap();
        reconcile_gmail_folder_sync(
            &mut db_mut,
            "g-1",
            "Trash",
            "TRASH",
            false,
            true,
            &HashSet::new(),
            &["gm2".into()],
            &[],
            &[],
        )
        .unwrap();
        let g_inbox_cnt: i64 = db_mut
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g-1' AND folder_path = 'INBOX'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let g_unread: i64 = db_mut
            .query_row(
                "SELECT unread FROM messages WHERE id = 'g-1:gm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let g_trash_fp: String = db_mut
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'g-1:gm2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(g_inbox_cnt, 1, "gm2 must not resurrect in INBOX");
        assert_eq!(g_unread, 0, "gm1 pending read must be preserved");
        assert_eq!(
            g_trash_fp, "Trash",
            "gm2 pending trash move must not be deleted"
        );
        drop(db_mut);

        // 3. Test publish_remote_mail_actions (IMAP + Gmail) & prepare_organize_secret (Microsoft :bundle refresh)
        let imap_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let imap_cmds_srv = Arc::clone(&imap_cmds);
        let imap_stop = Arc::new(AtomicBool::new(false));
        let imap_stop_srv = Arc::clone(&imap_stop);
        imap_listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            while !imap_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE UIDPLUS] ready\r\n");
                let mut rdr = std::io::BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tr = line.trim();
                    imap_cmds_srv.lock().unwrap().push(tr.to_owned());
                    let mut parts = tr.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT") {
                        let _ = s.write_all(
                            format!("* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("UID STORE") || upper.starts_with("UID EXPUNGE") {
                        let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                    } else if upper.starts_with("UID MOVE") {
                        let _ = s.write_all(
                            format!("* OK [COPYUID 2 11 201] moved\r\n{tag} OK UID MOVE\r\n")
                                .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let http_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        let http_stop = Arc::new(AtomicBool::new(false));
        let http_stop_srv = Arc::clone(&http_stop);
        let modify_bodies = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let modify_bodies_srv = Arc::clone(&modify_bodies);
        let ms_tok_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ms_tok_hits_srv = Arc::clone(&ms_tok_hits);
        http_listener.set_nonblocking(true).unwrap();
        let http_srv = std::thread::spawn(move || {
            while !http_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = http_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut rdr = std::io::BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if rdr.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                let mut auth_hdr = String::new();
                loop {
                    let mut h = String::new();
                    if rdr.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    } else if lower.starts_with("authorization:") {
                        auth_hdr = h.trim().to_owned();
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = rdr.read_exact(&mut body);
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                if req_line.starts_with("POST ") && !target.contains("/gmail/") {
                    ms_tok_hits_srv.fetch_add(1, Ordering::SeqCst);
                    let resp = json!({
                        "access_token": "ms-bundle-fresh-at",
                        "refresh_token": "ms-bundle-rt-2",
                        "expires_in": 3600
                    })
                    .to_string();
                    let _ = s.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp.len(),
                            resp
                        )
                        .as_bytes(),
                    );
                    continue;
                }
                let body_val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                modify_bodies_srv
                    .lock()
                    .unwrap()
                    .push((target.to_owned(), body_val));
                assert!(auth_hdr.contains("Bearer g-at-live"));
                let (status_line, resp) = if target.contains("gm-500") {
                    (
                        "HTTP/1.1 500 Internal Server Error",
                        json!({ "error": "server" }).to_string(),
                    )
                } else if target.contains("gm-429") {
                    (
                        "HTTP/1.1 429 Too Many Requests",
                        json!({ "error": "rate_limit" }).to_string(),
                    )
                } else if target.contains("gm-403") {
                    (
                        "HTTP/1.1 403 Forbidden",
                        json!({ "error": "forbidden" }).to_string(),
                    )
                } else {
                    (
                        "HTTP/1.1 200 OK",
                        json!({ "id": "gm1", "labelIds": ["INBOX"] }).to_string(),
                    )
                };
                let _ = s.write_all(
                    format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let cfg = json!({
            "imapPort": imap_port,
            "gmailPort": http_port,
            "microsoftTokenPort": http_port,
            "nowMs": 100_000
        })
        .to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let mut secrets = HashMap::new();
        secrets.insert("im-1".to_owned(), "pw-1".to_owned());
        secrets.insert(
            "g-1".to_owned(),
            json!({
                "accessToken": "g-at-live",
                "apiBaseUrl": format!("http://127.0.0.1:{http_port}/gmail/v1/users/me")
            })
            .to_string(),
        );
        secrets.insert(
            "ms-1".to_owned(),
            json!({
                "provider": "microsoft",
                "purpose": "imap",
                "accessToken": "ms-imap-only",
                "refreshToken": "ms-imap-rt",
                "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All offline_access",
                "expiresAtMs": 9_999_999_999i64
            })
            .to_string(),
        );
        secrets.insert(
            "ms-1:bundle".to_owned(),
            json!({
                "provider": "microsoft",
                "purpose": "bundle",
                "accessToken": "ms-bundle-stale",
                "refreshToken": "ms-bundle-rt-1",
                "grantedScopes": "Mail.ReadWrite Mail.Send offline_access",
                "expiresAtMs": 1
            })
            .to_string(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };

        // Offline defers cleanly without hitting network.
        set_online(false);
        let off_out = publish_remote_mail_actions(
            &mut host,
            "im-1",
            &[RemoteMailAction {
                action_id: "a-off".into(),
                account_id: "im-1".into(),
                mail_transport: "imap".into(),
                kind: "read".into(),
                unread: Some(0),
                starred: None,
                permanent: false,
                well: None,
                dest_well: None,
                src_folder: "INBOX".into(),
                dest_folder: String::new(),
                uid: 10,
                uid_validity: 1,
                gmail_id: String::new(),
                src_label_id: String::new(),
                dest_label_id: String::new(),
                src_well: "inbox".into(),
            }],
        );
        assert!(matches!(
            off_out[0].1,
            RemoteActionOutcome::Deferred {
                code: "offline",
                ..
            }
        ));

        set_online(true);
        let imap_outs = publish_remote_mail_actions(
            &mut host,
            "im-1",
            &[
                RemoteMailAction {
                    action_id: "a-read".into(),
                    account_id: "im-1".into(),
                    mail_transport: "imap".into(),
                    kind: "read".into(),
                    unread: Some(0),
                    starred: None,
                    permanent: false,
                    well: None,
                    dest_well: None,
                    src_folder: "INBOX".into(),
                    dest_folder: String::new(),
                    uid: 10,
                    uid_validity: 1,
                    gmail_id: String::new(),
                    src_label_id: String::new(),
                    dest_label_id: String::new(),
                    src_well: "inbox".into(),
                },
                RemoteMailAction {
                    action_id: "a-star".into(),
                    account_id: "im-1".into(),
                    mail_transport: "imap".into(),
                    kind: "star".into(),
                    unread: None,
                    starred: Some(1),
                    permanent: false,
                    well: None,
                    dest_well: None,
                    src_folder: "INBOX".into(),
                    dest_folder: String::new(),
                    uid: 10,
                    uid_validity: 1,
                    gmail_id: String::new(),
                    src_label_id: String::new(),
                    dest_label_id: String::new(),
                    src_well: "inbox".into(),
                },
                RemoteMailAction {
                    action_id: "a-move".into(),
                    account_id: "im-1".into(),
                    mail_transport: "imap".into(),
                    kind: "remove".into(),
                    unread: None,
                    starred: None,
                    permanent: false,
                    well: Some("archive".into()),
                    dest_well: Some("archive".into()),
                    src_folder: "INBOX".into(),
                    dest_folder: "Archive".into(),
                    uid: 11,
                    uid_validity: 1,
                    gmail_id: String::new(),
                    src_label_id: String::new(),
                    dest_label_id: String::new(),
                    src_well: "inbox".into(),
                },
                RemoteMailAction {
                    action_id: "a-perm".into(),
                    account_id: "im-1".into(),
                    mail_transport: "imap".into(),
                    kind: "remove".into(),
                    unread: None,
                    starred: None,
                    permanent: true,
                    well: None,
                    dest_well: None,
                    src_folder: "INBOX".into(),
                    dest_folder: "INBOX".into(),
                    uid: 12,
                    uid_validity: 1,
                    gmail_id: String::new(),
                    src_label_id: String::new(),
                    dest_label_id: String::new(),
                    src_well: "inbox".into(),
                },
            ],
        );
        assert!(matches!(
            imap_outs[0].1,
            RemoteActionOutcome::Completed { .. }
        ));
        assert!(matches!(
            imap_outs[1].1,
            RemoteActionOutcome::Completed { .. }
        ));
        assert!(matches!(
            imap_outs[2].1,
            RemoteActionOutcome::Completed {
                new_uid: Some(201),
                new_uid_validity: Some(2),
                ..
            }
        ));
        assert!(matches!(
            imap_outs[3].1,
            RemoteActionOutcome::Completed { .. }
        ));
        let cmds_guard = imap_cmds.lock().unwrap();
        assert!(cmds_guard
            .iter()
            .any(|c| c.contains("UID STORE 10 +FLAGS.SILENT (\\Seen)")));
        assert!(cmds_guard
            .iter()
            .any(|c| c.contains("UID STORE 10 +FLAGS.SILENT (\\Flagged)")));
        assert!(cmds_guard
            .iter()
            .any(|c| c.contains("UID MOVE 11 \"Archive\"")));
        assert!(cmds_guard
            .iter()
            .any(|c| c.contains("UID STORE 12 +FLAGS.SILENT (\\Deleted)")));
        assert!(cmds_guard.iter().any(|c| c.contains("UID EXPUNGE 12")));

        let gmail_outs = publish_remote_mail_actions(
            &mut host,
            "g-1",
            &[
                RemoteMailAction {
                    action_id: "g-ok".into(),
                    account_id: "g-1".into(),
                    mail_transport: "gmail_api".into(),
                    kind: "star".into(),
                    unread: None,
                    starred: Some(1),
                    permanent: false,
                    well: None,
                    dest_well: None,
                    src_folder: "INBOX".into(),
                    dest_folder: String::new(),
                    uid: 100,
                    uid_validity: 1,
                    gmail_id: "gm1".into(),
                    src_label_id: "INBOX".into(),
                    dest_label_id: String::new(),
                    src_well: "inbox".into(),
                },
                RemoteMailAction {
                    action_id: "g-429".into(),
                    account_id: "g-1".into(),
                    mail_transport: "gmail_api".into(),
                    kind: "read".into(),
                    unread: Some(0),
                    starred: None,
                    permanent: false,
                    well: None,
                    dest_well: None,
                    src_folder: "INBOX".into(),
                    dest_folder: String::new(),
                    uid: 100,
                    uid_validity: 1,
                    gmail_id: "gm-429".into(),
                    src_label_id: "INBOX".into(),
                    dest_label_id: String::new(),
                    src_well: "inbox".into(),
                },
                RemoteMailAction {
                    action_id: "g-403".into(),
                    account_id: "g-1".into(),
                    mail_transport: "gmail_api".into(),
                    kind: "read".into(),
                    unread: Some(0),
                    starred: None,
                    permanent: false,
                    well: None,
                    dest_well: None,
                    src_folder: "INBOX".into(),
                    dest_folder: String::new(),
                    uid: 100,
                    uid_validity: 1,
                    gmail_id: "gm-403".into(),
                    src_label_id: "INBOX".into(),
                    dest_label_id: String::new(),
                    src_well: "inbox".into(),
                },
                RemoteMailAction {
                    action_id: "g-500".into(),
                    account_id: "g-1".into(),
                    mail_transport: "gmail_api".into(),
                    kind: "read".into(),
                    unread: Some(0),
                    starred: None,
                    permanent: false,
                    well: None,
                    dest_well: None,
                    src_folder: "INBOX".into(),
                    dest_folder: String::new(),
                    uid: 100,
                    uid_validity: 1,
                    gmail_id: "gm-500".into(),
                    src_label_id: "INBOX".into(),
                    dest_label_id: String::new(),
                    src_well: "inbox".into(),
                },
            ],
        );
        assert!(matches!(
            gmail_outs[0].1,
            RemoteActionOutcome::Completed { .. }
        ));
        assert!(matches!(
            gmail_outs[1].1,
            RemoteActionOutcome::Deferred { .. }
        ));
        assert!(matches!(
            gmail_outs[2].1,
            RemoteActionOutcome::Failed { .. }
        ));
        assert!(matches!(
            gmail_outs[3].1,
            RemoteActionOutcome::Unknown { .. }
        ));

        // Microsoft :bundle refresh via prepare_organize_secret keeps ms-1 IMAP token untouched.
        let refreshed_ms = prepare_organize_secret(&mut host, &json!({ "accountId": "ms-1" }))
            .unwrap()
            .unwrap();
        assert!(refreshed_ms.contains("ms-bundle-fresh-at"));
        assert_eq!(ms_tok_hits.load(Ordering::SeqCst), 1);
        assert!(host
            .read_secret("ms-1")
            .unwrap()
            .unwrap()
            .contains("ms-imap-only"));

        http_stop.store(true, Ordering::SeqCst);
        imap_stop.store(true, Ordering::SeqCst);
        http_srv.join().unwrap();
        imap_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn imap_publish_clears_selected_folder_after_select_failure_or_read_only() {
        use std::io::{BufRead as _, Write as _};
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-imap-select-reset-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             INSERT INTO accounts VALUES ('im-sel','im@example.test','im@example.test','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'IM',NULL,'password','imap',1);",
        )
        .unwrap();
        drop(db);

        let imap_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let imap_cmds_srv = Arc::clone(&imap_cmds);
        let imap_stop = Arc::new(AtomicBool::new(false));
        let imap_stop_srv = Arc::clone(&imap_stop);
        let imap_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            while !imap_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE UIDPLUS] ready\r\n");
                let mut rdr = std::io::BufReader::new(s.try_clone().unwrap());
                let mut current_rw_inbox = false;
                loop {
                    let mut line = String::new();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tr = line.trim().to_owned();
                    imap_cmds_srv.lock().unwrap().push(tr.clone());
                    let mut parts = tr.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT \"INBOX\"") {
                        current_rw_inbox = true;
                        let _ = s.write_all(
                            format!("* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("SELECT \"MISSING\"") {
                        current_rw_inbox = false;
                        let _ =
                            s.write_all(format!("{tag} NO [NONEXISTENT] missing\r\n").as_bytes());
                    } else if upper.starts_with("SELECT \"READONLY\"") {
                        current_rw_inbox = false;
                        let _ = s.write_all(
                            format!("* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-ONLY] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("UID STORE") {
                        if current_rw_inbox {
                            let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                        } else {
                            let _ = s.write_all(
                                format!("{tag} BAD no writable mailbox selected\r\n").as_bytes(),
                            );
                        }
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let cfg = json!({ "imapPort": imap_port, "nowMs": 100_000 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert("im-sel".to_owned(), "pw-sel".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        let mk = |id: &str, folder: &str, uid: i64| RemoteMailAction {
            action_id: id.into(),
            account_id: "im-sel".into(),
            mail_transport: "imap".into(),
            kind: "read".into(),
            unread: Some(0),
            starred: None,
            permanent: false,
            well: None,
            dest_well: None,
            src_folder: folder.into(),
            dest_folder: String::new(),
            uid,
            uid_validity: 1,
            gmail_id: String::new(),
            src_label_id: String::new(),
            dest_label_id: String::new(),
            src_well: "inbox".into(),
        };

        let outs = publish_remote_mail_actions(
            &mut host,
            "im-sel",
            &[
                mk("a1", "INBOX", 10),
                mk("a2", "Missing", 11),
                mk("a3", "INBOX", 12),
                mk("a4", "ReadOnly", 13),
                mk("a5", "INBOX", 14),
            ],
        );
        let by_id: HashMap<&str, &RemoteActionOutcome> =
            outs.iter().map(|(id, out)| (id.as_str(), out)).collect();
        assert!(matches!(by_id["a1"], RemoteActionOutcome::Completed { .. }));
        assert!(matches!(by_id["a2"], RemoteActionOutcome::Failed { .. }));
        assert!(matches!(by_id["a3"], RemoteActionOutcome::Completed { .. }));
        assert!(matches!(by_id["a4"], RemoteActionOutcome::Failed { .. }));
        assert!(matches!(by_id["a5"], RemoteActionOutcome::Completed { .. }));

        let select_inbox_count = imap_cmds
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.contains("SELECT \"INBOX\""))
            .count();
        assert_eq!(select_inbox_count, 3);

        imap_stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_s3_gmail_incremental_pagination_failed_gid_and_folder_counts() {
        let dir = std::env::temp_dir().join(format!("morrow-w3s3-gmail-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"test-cid.apps.googleusercontent.com","client_secret":"test-sec","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token"}}"#,
        )
        .unwrap();

        {
            let mut db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER DEFAULT 0, unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0, PRIMARY KEY (account_id, path));
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 0, body_warning TEXT, gmail_id TEXT, has_body INTEGER);",
            )
            .unwrap();
            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "g-w3s3",
                    email: "user@gmail.example",
                    username: "user@gmail.example",
                    profile: "gmail",
                    imap_host: "",
                    imap_port: 0,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "oauth2",
                    mail_transport: "gmail_api",
                    display_name: Some("Gmail"),
                    created_at: 1000,
                },
                Some(&[(
                    "INBOX".to_owned(),
                    "Inbox".to_owned(),
                    Some("inbox".to_owned()),
                    Some("INBOX".to_owned()),
                )]),
                true,
            )
            .unwrap();
        }

        let mode = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mode_srv = Arc::clone(&mode);
        let g3_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g3_attempts_srv = Arc::clone(&g3_attempts);
        let req_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let req_paths_srv = Arc::clone(&req_paths);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let api_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut rdr = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if rdr.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if rdr.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                req_paths_srv.lock().unwrap().push(target.clone());
                let cur_mode = mode_srv.load(Ordering::SeqCst);

                let (status, resp) = if target.contains("/messages?") {
                    if cur_mode == 0 || cur_mode == 4 {
                        if target.contains("pageToken=tok-2") {
                            (
                                "HTTP/1.1 200 OK",
                                json!({
                                    "messages": [
                                        { "id": "g2" },
                                        { "id": "g3" },
                                        { "id": "gfail" }
                                    ]
                                })
                                .to_string(),
                            )
                        } else {
                            (
                                "HTTP/1.1 200 OK",
                                json!({
                                    "messages": [{ "id": "g1" }],
                                    "nextPageToken": "tok-2"
                                })
                                .to_string(),
                            )
                        }
                    } else if cur_mode == 2 {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "messages": [{ "id": "g1" }, { "id": "g2" }, { "id": "g3" }, { "id": "g4" }]
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "messages": [{ "id": "g1" }, { "id": "g2" }, { "id": "g3" }, { "id": "g4" }, { "id": "g5" }]
                            })
                            .to_string(),
                        )
                    }
                } else if target.contains("/history?") {
                    if cur_mode == 1 {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "history": [{
                                    "id": "200",
                                    "messagesAdded": [{ "message": { "id": "g4", "labelIds": ["INBOX", "UNREAD"] } }]
                                }],
                                "historyId": "200"
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            "HTTP/1.1 404 Not Found",
                            json!({ "error": { "code": 404, "message": "Requested entity was not found." } }).to_string(),
                        )
                    }
                } else if target.contains("/messages/gfail") {
                    if cur_mode == 0 {
                        (
                            "HTTP/1.1 500 Internal Server Error",
                            json!({ "error": { "code": 500, "message": "backend fail" } })
                                .to_string(),
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "id": "gfail",
                                "threadId": "t-gfail",
                                "historyId": "100",
                                "labelIds": ["INBOX", "UNREAD"],
                                "snippet": "Recovered",
                                "payload": {
                                    "headers": [
                                        { "name": "Subject", "value": "Gfail Recovered" },
                                        { "name": "From", "value": "Sender <sf@example>" },
                                        { "name": "Date", "value": "Tue, 08 Dec 2026 12:00:00 +0000" }
                                    ]
                                }
                            })
                            .to_string(),
                        )
                    }
                } else if target.contains("/messages/g3") {
                    let attempt = g3_attempts_srv.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        (
                            "HTTP/1.1 503 Service Unavailable",
                            json!({ "error": { "code": 503, "message": "try again" } }).to_string(),
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            json!({
                                "id": "g3",
                                "threadId": "tg3",
                                "historyId": "100",
                                "labelIds": ["INBOX", "UNREAD"],
                                "snippet": "Retried ok",
                                "payload": {
                                    "headers": [
                                        { "name": "Subject", "value": "G3 Retried" },
                                        { "name": "From", "value": "Sender <s3@example>" },
                                        { "name": "Date", "value": "Tue, 08 Dec 2026 12:00:00 +0000" }
                                    ]
                                }
                            })
                            .to_string(),
                        )
                    }
                } else {
                    let gid = target
                        .split("/messages/")
                        .nth(1)
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("g1");
                    let unread_label = if gid == "g2" {
                        json!(["INBOX"])
                    } else {
                        json!(["INBOX", "UNREAD"])
                    };
                    let hist = match cur_mode {
                        0 | 4 => "100",
                        1 => "200",
                        2 => "300",
                        _ => "400",
                    };
                    let parts = if gid == "g1" || gid == "g4" {
                        json!([{
                            "partId": "1",
                            "filename": "report.pdf",
                            "mimeType": "application/pdf",
                            "body": { "attachmentId": format!("att-{gid}"), "size": 1234 },
                            "headers": [{ "name": "Content-Disposition", "value": "attachment; filename=\"report.pdf\"" }]
                        }])
                    } else {
                        json!([])
                    };
                    (
                        "HTTP/1.1 200 OK",
                        json!({
                            "id": gid,
                            "threadId": format!("t-{gid}"),
                            "historyId": hist,
                            "labelIds": unread_label,
                            "snippet": format!("Snippet {gid}"),
                            "payload": {
                                "headers": [
                                    { "name": "Subject", "value": format!("Subj {gid}") },
                                    { "name": "From", "value": "Sender <s@example>" },
                                    { "name": "Date", "value": "Tue, 08 Dec 2026 12:00:00 +0000" }
                                ],
                                "parts": parts
                            }
                        })
                        .to_string(),
                    )
                };
                let _ = s.write_all(
                    format!(
                        "{status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let cfg = json!({ "gmailPort": api_port, "nowMs": 1_765_200_000_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert(
            "g-w3s3".to_owned(),
            json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-w3s3",
                "refreshToken": "rt-w3s3",
                "expiresAtMs": 9_999_999_999_999_i64,
                "googleClientId": "test-cid.apps.googleusercontent.com",
                "grantedScopes": "https://www.googleapis.com/auth/gmail.modify https://mail.google.com/"
            })
            .to_string(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // 1. Initial paginated sync: g1 (unread + attachment), g2 (read), g3 (503 -> retried), gfail (500 -> fails cleanly without inserting gfail)
        let r1 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-w3s3", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
        );
        assert_eq!(r1["value"]["success"], true, "{r1}");
        assert_eq!(r1["value"]["data"]["sync"]["state"], "error", "{r1}");
        assert!(
            g3_attempts.load(Ordering::SeqCst) >= 2,
            "g3 must retry on 503"
        );

        let db = open_mail_db(Some(&dir)).unwrap();
        let gfail_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g-w3s3' AND gmail_id = 'gfail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            gfail_count, 0,
            "failed messages.get must not persist a partial row"
        );
        assert!(!load_gmail_folder_sync_state(&db, "g-w3s3", "INBOX").initial_sync_done);
        let (g1_att, g1_comp): (i64, i64) = db
            .query_row(
                "SELECT has_attachments, body_complete FROM messages WHERE gmail_id = 'g1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((g1_att, g1_comp), (1, 0));
        drop(db);

        // 1b. Finish bootstrap when server recovers -> commits all rows & folder counts + historyId=100 + initialSyncDone=true
        mode.store(4, Ordering::SeqCst);
        let r1b = list_from_network(
            &mut host,
            &json!({ "accountId": "g-w3s3", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
        );
        assert_eq!(r1b["value"]["success"], true, "{r1b}");
        assert_eq!(r1b["value"]["data"]["sync"]["state"], "done", "{r1b}");
        assert_eq!(r1b["value"]["data"]["initialSyncDone"], true);

        let db = open_mail_db(Some(&dir)).unwrap();
        let (f_tot, f_unr, f_synced): (i64, i64, Option<i64>) = db
            .query_row(
                "SELECT total, unread, synced_at FROM folders WHERE account_id = 'g-w3s3' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((f_tot, f_unr), (4, 3));
        assert!(f_synced.is_some());
        let st1 = load_gmail_folder_sync_state(&db, "g-w3s3", "INBOX");
        assert_eq!(st1.history_id, "100");
        assert!(st1.initial_sync_done);
        drop(db);

        // 2. Warm incremental sync uses users.history.list (startHistoryId=100) and discovers g4
        req_paths.lock().unwrap().clear();
        mode.store(1, Ordering::SeqCst);
        let r2 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-w3s3", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
        );
        assert_eq!(r2["value"]["success"], true, "{r2}");
        {
            let paths = req_paths.lock().unwrap();
            assert!(paths
                .iter()
                .any(|p| p.contains("/history?startHistoryId=100")));
            assert!(
                paths
                    .iter()
                    .any(|p| p.contains("/messages/g4?format=full&fields=")),
                "Gmail sync detail must request format=full&fields=... for attachment detection: {paths:?}"
            );
        }
        let db = open_mail_db(Some(&dir)).unwrap();
        let (f_tot2, f_unr2): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g-w3s3' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((f_tot2, f_unr2), (5, 4));
        assert_eq!(
            load_gmail_folder_sync_state(&db, "g-w3s3", "INBOX").history_id,
            "200"
        );
        drop(db);

        // 3. Expired historyId (404) automatically re-bootstraps full messages.list -> historyId=300
        mode.store(2, Ordering::SeqCst);
        let r3 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-w3s3", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
        );
        assert_eq!(r3["value"]["success"], true, "{r3}");
        let db = open_mail_db(Some(&dir)).unwrap();
        assert_eq!(
            load_gmail_folder_sync_state(&db, "g-w3s3", "INBOX").history_id,
            "300"
        );
        drop(db);

        // 4. Widening syncHorizonDays (30 -> 90) triggers rebootstrap via q=after:... without calling /history
        req_paths.lock().unwrap().clear();
        mode.store(3, Ordering::SeqCst);
        let r4 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-w3s3", "folderId": "INBOX", "syncHorizonDays": 90, "limit": 50 }),
        );
        assert_eq!(r4["value"]["success"], true, "{r4}");
        let paths = req_paths.lock().unwrap();
        assert!(paths
            .iter()
            .any(|p| p.contains("/messages?") && p.contains("after%3A") || p.contains("after:")));
        assert!(!paths.iter().any(|p| p.contains("/history?")));

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_s3_imap_uid_cursor_chunking_no_bad_zero_diff_and_mime_tz() {
        let dir = std::env::temp_dir().join(format!("morrow-w3s3-imap-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // NEW-P2-02: negative timezone offset must not be stripped
        let utc_ms = parse_rfc2822_or_imap_date_ms("Tue, 08 Dec 2026 10:00:00 +0000").unwrap();
        let est_ms = parse_rfc2822_or_imap_date_ms("Tue, 08 Dec 2026 10:00:00 -0500").unwrap();
        assert_eq!(est_ms - utc_ms, 5 * 3600 * 1000);

        // Z1-06 + NEW-P1-08: recursive multipart + charset + RFC 2047 + attachment metadata
        let boundary = "outer_bnd";
        let inner = "inner_alt";
        let mut raw_mime = Vec::new();
        raw_mime.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Type: multipart/alternative; boundary=\"{inner}\"\r\n\r\n\
                 --{inner}\r\nContent-Type: text/plain; charset=\"iso-8859-1\"\r\n\r\nCaf"
            )
            .as_bytes(),
        );
        raw_mime.push(0xE9); // 'é' in ISO-8859-1
        raw_mime.extend_from_slice(
            format!(
                "\r\n--{inner}\r\nContent-Type: text/html; charset=\"utf-8\"\r\n\r\n<p>Caf\u{00e9}</p>\r\n--{inner}--\r\n\
                 --{boundary}\r\nContent-Type: application/pdf; name=\"invoice.pdf\"\r\nContent-Disposition: attachment; filename=\"=?UTF-8?B?aW52b2ljZS5wZGY=?=\"\r\n\r\nPDFBYTES\r\n--{boundary}--\r\n"
            )
            .as_bytes(),
        );
        let hdrs = vec![(
            "content-type".to_owned(),
            format!("multipart/mixed; boundary=\"{boundary}\""),
        )];
        let parsed = extract_imap_mime_parts_with_cid(&hdrs, &raw_mime, 1024 * 1024, false);
        assert!(
            parsed.text_body.contains("Caf\u{00e9}"),
            "{:?}",
            parsed.text_body
        );
        assert_eq!(parsed.html_body.as_deref(), Some("<p>Caf\u{00e9}</p>"));
        assert!(!parsed.attachments.is_empty());
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0]["filename"], "invoice.pdf");

        {
            let mut db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER DEFAULT 0, unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0, PRIMARY KEY (account_id, path));
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 0, body_warning TEXT, gmail_id TEXT, has_body INTEGER);",
            )
            .unwrap();
            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "im-w3s3",
                    email: "u@imap.example",
                    username: "u@imap.example",
                    profile: "custom",
                    imap_host: "127.0.0.1",
                    imap_port: 143,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "password",
                    mail_transport: "imap",
                    display_name: Some("IMAP"),
                    created_at: 1000,
                },
                Some(&[(
                    "INBOX".to_owned(),
                    "INBOX".to_owned(),
                    Some("inbox".to_owned()),
                    None,
                )]),
                false,
            )
            .unwrap();
        }

        let cmds = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let cmds_srv = Arc::clone(&cmds);
        let fail_search = Arc::new(AtomicBool::new(false));
        let fail_search_srv = Arc::clone(&fail_search);
        let max_uid_srv = Arc::new(std::sync::atomic::AtomicI64::new(45));
        let max_uid_srv_cl = Arc::clone(&max_uid_srv);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let imap_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader as StdBufReader, Write};
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK imap-w3s3\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    cmds_srv.lock().unwrap().push(cmd.to_owned());
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let top = max_uid_srv_cl.load(Ordering::SeqCst);
                        let _ = s.write_all(
                            format!("* {top} EXISTS\r\n* OK [UIDVALIDITY 88] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper == "UID SEARCH ALL" {
                        if fail_search_srv.load(Ordering::SeqCst) {
                            let _ =
                                s.write_all(format!("{tag} NO SEARCH unsupported\r\n").as_bytes());
                            continue;
                        }
                        let top = max_uid_srv_cl.load(Ordering::SeqCst);
                        let joined = (1..=top)
                            .map(|u| u.to_string())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let _ = s.write_all(
                            format!("* SEARCH {joined}\r\n{tag} OK UID SEARCH\r\n").as_bytes(),
                        );
                    } else if let Some(after) = upper.strip_prefix("UID SEARCH UID ") {
                        if fail_search_srv.load(Ordering::SeqCst) {
                            let _ =
                                s.write_all(format!("{tag} NO SEARCH unsupported\r\n").as_bytes());
                            continue;
                        }
                        let start = after
                            .split(':')
                            .next()
                            .and_then(|n| n.trim().parse::<i64>().ok())
                            .unwrap_or(1);
                        let top = max_uid_srv_cl.load(Ordering::SeqCst);
                        let joined = (start..=top)
                            .map(|u| u.to_string())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let search = if joined.is_empty() {
                            "* SEARCH\r\n".to_owned()
                        } else {
                            format!("* SEARCH {joined}\r\n")
                        };
                        let _ = s.write_all(format!("{search}{tag} OK UID SEARCH\r\n").as_bytes());
                    } else if let Some(after) = upper.strip_prefix("UID FETCH ") {
                        let req_spec = after.split_whitespace().next().unwrap_or("");
                        let req_uids: Vec<i64> = req_spec
                            .split(',')
                            .filter_map(|p| p.parse::<i64>().ok())
                            .collect();
                        let flags_only = upper.contains("(UID FLAGS)");
                        for (idx, &uid) in req_uids.iter().enumerate() {
                            if flags_only {
                                let _ = s.write_all(
                                    format!("* {} FETCH (UID {uid} FLAGS ())\r\n", idx + 1)
                                        .as_bytes(),
                                );
                                continue;
                            }
                            let hdr = format!("From: A <a@example>\r\nSubject: Msg {uid}\r\nMessage-ID: <m{uid}@ex>\r\nDate: Tue, 08 Dec 2026 10:00:00 -0500\r\n\r\n");
                            let bs = if uid == 45 {
                                "((\"text\" \"plain\" (\"charset\" \"utf-8\") NIL NIL \"7bit\" 10 1)(\"application\" \"pdf\" (\"name\" \"doc.pdf\") NIL NIL \"base64\" 512) \"mixed\")"
                            } else {
                                "(\"text\" \"plain\" (\"charset\" \"utf-8\") NIL NIL \"7bit\" 10 1)"
                            };
                            let _ = s.write_all(
                                format!(
                                    "* {} FETCH (UID {uid} FLAGS () RFC822.SIZE 4096 BODYSTRUCTURE {bs} BODY[HEADER] {{{}}}\r\n{hdr} BODY[TEXT]<0> {{7}}\r\nPreview)\r\n",
                                    idx + 1,
                                    hdr.len()
                                )
                                .as_bytes(),
                            );
                        }
                        let _ = s.write_all(format!("{tag} OK UID FETCH\r\n").as_bytes());
                    } else if upper.starts_with("UID STORE ") {
                        let _ = s.write_all(format!("{tag} OK UID STORE\r\n").as_bytes());
                    } else if upper.starts_with("LIST ") {
                        let _ = s.write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let cfg = json!({ "imapPort": imap_port, "nowMs": 1_765_200_000_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert("im-w3s3".to_owned(), "pw".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // 1. Initial sync 45 UIDs -> 20-UID chunks (chunks <= 20), UID 45 has BODYSTRUCTURE attachment + body_complete=0
        let r1 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-w3s3", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r1["value"]["success"], true, "{r1}");
        {
            let guard = cmds.lock().unwrap();
            let fetch_chunks: Vec<usize> = guard
                .iter()
                .filter_map(|c| {
                    let rest = c.split("UID FETCH ").nth(1)?;
                    if rest.contains("(UID FLAGS)") {
                        return None;
                    }
                    Some(rest.split_whitespace().next()?.split(',').count())
                })
                .collect();
            assert!(!fetch_chunks.is_empty());
            assert!(
                fetch_chunks.iter().all(|&n| n <= 20),
                "chunks must be <= 20: {fetch_chunks:?}"
            );
        }
        let db = open_mail_db(Some(&dir)).unwrap();
        let (u45_att, u45_comp): (i64, i64) = db
            .query_row(
                "SELECT has_attachments, body_complete FROM messages WHERE account_id = 'im-w3s3' AND uid = 45",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((u45_att, u45_comp), (1, 0));
        let uid_cursor: i64 = db
            .query_row(
                "SELECT uid_cursor FROM folders WHERE account_id = 'im-w3s3' AND path = 'INBOX'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(uid_cursor, 45);
        drop(db);

        // 2. Warm incremental sync -> uses UID SEARCH UID 46:* (NOT UID SEARCH ALL)
        cmds.lock().unwrap().clear();
        let r2 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-w3s3", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r2["value"]["success"], true, "{r2}");
        {
            let guard = cmds.lock().unwrap();
            assert!(
                guard.iter().any(|c| c.contains("UID SEARCH UID 46:*")),
                "expected UID SEARCH UID 46:*, got {guard:?}"
            );
            assert!(!guard.iter().any(|c| c.contains("UID SEARCH ALL")));
        }

        // Direct 0-diff invariant: reconcile_imap_folder_sync_detailed with 0 diffs performs ZERO UPDATE messages
        {
            let mut db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TEMP TABLE msg_upd_log (id TEXT);
                 CREATE TEMP TRIGGER tr_msg_upd AFTER UPDATE ON messages BEGIN
                   INSERT INTO msg_upd_log VALUES (NEW.id);
                 END;",
            )
            .unwrap();
            let flag_updates: Vec<(i64, bool, bool)> = (1..=45).map(|u| (u, true, false)).collect();
            reconcile_imap_folder_sync_detailed(
                &mut db,
                "im-w3s3",
                "INBOX",
                45,
                88,
                88,
                false,
                &HashSet::new(),
                &[],
                &flag_updates,
                &[],
                true,
                Some(true),
                1_765_200_005_000,
            )
            .unwrap();
            let updates: i64 = db
                .query_row("SELECT COUNT(*) FROM msg_upd_log", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                updates, 0,
                "0 remote diffs must perform 0 UPDATE statements on messages"
            );
        }

        // 3. UID SEARCH returning NO/BAD MUST return sync error (never silent 0-message wipe)
        fail_search.store(true, Ordering::SeqCst);
        let r3 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-w3s3", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r3["value"]["data"]["sync"]["state"], "error", "{r3}");
        let db = open_mail_db(Some(&dir)).unwrap();
        let kept: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'im-w3s3'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 45);
        drop(db);

        // 4. Per-rule since_uid independence in execute_imap_on_sync_rules
        {
            let mut db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS inbox_rules (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL,
                    name TEXT NOT NULL DEFAULT '',
                    enabled INTEGER NOT NULL DEFAULT 1,
                    match_json TEXT NOT NULL DEFAULT '{}',
                    actions_json TEXT NOT NULL DEFAULT '{}',
                    since_uid INTEGER NOT NULL DEFAULT 0,
                    position INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
            db.execute(
                "INSERT INTO inbox_rules (id, account_id, name, enabled, match_json, actions_json, since_uid, position)
                 VALUES ('r-1', 'im-w3s3', 'R1', 1, '{}', '{}', 46, 0),
                        ('r-2', 'im-w3s3', 'R2', 1, '{}', '{}', 45, 1)",
                [],
            )
            .unwrap();
            let account = account_by_id(&db, "im-w3s3").unwrap();
            let rows = vec![OwnedImapRow {
                id: "im-w3s3:imap:88:46".into(),
                uid: 46,
                uid_validity: 88,
                thread_id: "t46".into(),
                rfc_id: None,
                in_reply_to: None,
                subject: "Spam 46".into(),
                snippet: "s".into(),
                from_addr: "spam@x".into(),
                bare_from: "spam@x".into(),
                from_display_name: String::new(),
                to_json: "[]".into(),
                cc_json: "[]".into(),
                recipient_headers_json: "{\"replyTo\":[]}".into(),
                date_iso: "2026-12-08T15:00:00Z".into(),
                list_sort_ts: 1,
                unread: true,
                starred: false,
                is_draft: false,
                text_body: "Preview".into(),
                html_body: None,
                has_attachments: false,
                attachments_json: "[]".into(),
                body_complete: false,
                list_unsubscribe_json: None,
                decoded_attachments: Vec::new(),
            }];
            let all_set: HashSet<i64> = [46].into_iter().collect();
            fn mock_rule_planner(rules: &Value, msgs: &Value) -> Value {
                let arr = rules.as_array().cloned().unwrap_or_default();
                let mut actions = Vec::new();
                for rule in arr {
                    let rid = rule["id"].as_str().unwrap_or("");
                    let since = rule["sinceUid"].as_i64().unwrap_or(0);
                    for m in msgs.as_array().cloned().unwrap_or_default() {
                        let uid = m["uid"].as_i64().unwrap_or(0);
                        if uid > since {
                            actions.push(json!({
                                "ruleId": rid,
                                "accountId": "im-w3s3",
                                "messageId": m["id"],
                                "uid": uid,
                                "uidValidity": 88,
                                "markRead": true,
                                "moveTo": ""
                            }));
                        }
                    }
                }
                Value::Array(actions)
            }
            // r-1 has since_uid=46 so uid 46 is skipped; r-2 has since_uid=45 so uid 46 is evaluated!
            execute_imap_on_sync_rules(
                &mut host,
                &mut db,
                &account,
                "INBOX",
                88,
                &all_set,
                &rows,
                mock_rule_planner,
            );
            let s1: i64 = db
                .query_row(
                    "SELECT since_uid FROM inbox_rules WHERE id = 'r-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let s2: i64 = db
                .query_row(
                    "SELECT since_uid FROM inbox_rules WHERE id = 'r-2'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!((s1, s2), (46, 46));
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_s3_fix_once_history_limit_imap_resume_and_star_guard() {
        let dir = std::env::temp_dir().join(format!("morrow-w3s3-fixonce-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"test-cid.apps.googleusercontent.com","client_secret":"test-sec","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token"}}"#,
        )
        .unwrap();

        {
            let mut db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER DEFAULT 0, unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0, synced_at INTEGER, uid_cursor INTEGER DEFAULT 0, initial_sync_done INTEGER DEFAULT 1, PRIMARY KEY (account_id, path));
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 0, body_warning TEXT, gmail_id TEXT, has_body INTEGER);
                 CREATE TABLE mail_actions (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, message_id TEXT NOT NULL, intent_json TEXT NOT NULL, source_json TEXT NOT NULL DEFAULT '{}', phase TEXT NOT NULL);",
            )
            .unwrap();
            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "g-hist",
                    email: "h@gmail.example",
                    username: "h@gmail.example",
                    profile: "gmail",
                    imap_host: "",
                    imap_port: 0,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "oauth2",
                    mail_transport: "gmail_api",
                    display_name: Some("Gmail"),
                    created_at: 1000,
                },
                Some(&[(
                    "INBOX".to_owned(),
                    "Inbox".to_owned(),
                    Some("inbox".to_owned()),
                    Some("INBOX".to_owned()),
                )]),
                true,
            )
            .unwrap();
            save_gmail_folder_sync_state(
                &db,
                "g-hist",
                "INBOX",
                &crate::storage::GmailFolderSyncState {
                    history_id: "500".to_owned(),
                    page_token: String::new(),
                    initial_sync_done: true,
                    horizon_days: Some(30),
                    has_stored_horizon: true,
                },
                1_000,
            );

            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "im-warm",
                    email: "w@imap.example",
                    username: "w@imap.example",
                    profile: "custom",
                    imap_host: "127.0.0.1",
                    imap_port: 143,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "password",
                    mail_transport: "imap",
                    display_name: Some("IMAP"),
                    created_at: 1000,
                },
                Some(&[(
                    "INBOX".to_owned(),
                    "INBOX".to_owned(),
                    Some("inbox".to_owned()),
                    None,
                )]),
                false,
            )
            .unwrap();
            db.execute(
                "UPDATE folders SET uid_validity = 88, uid_cursor = 10, synced_at = 1000, initial_sync_done = 1 WHERE account_id = 'im-warm' AND path = 'INBOX'",
                [],
            )
            .unwrap();
            for uid in 1..=10 {
                db.execute(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread, starred)
                     VALUES (?1, 'im-warm', 'INBOX', ?2, 88, ?3, ?4, 's', 'a@ex', '2026-12-08T10:00:00Z', ?5, 0, ?6)",
                    params![
                        format!("im-warm:imap:88:{uid}"),
                        uid,
                        format!("t{uid}"),
                        format!("Msg {uid}"),
                        1000 + uid,
                        i64::from(uid == 5),
                    ],
                )
                .unwrap();
            }
            // Pending offline star action on UID 5 (starred=1 locally while server has empty FLAGS).
            db.execute(
                "INSERT INTO mail_actions (id, account_id, message_id, intent_json, source_json, phase)
                 VALUES ('act-star-5', 'im-warm', 'im-warm:imap:88:5', '{\"kind\":\"star\",\"starred\":1}', '{}', 'accepted')",
                [],
            )
            .unwrap();
        }

        // 1. Gmail history.list hitting >10 pages must NOT fall through to bootstrap /messages?
        let g_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let g_paths_srv = Arc::clone(&g_paths);
        let g_stop = Arc::new(AtomicBool::new(false));
        let g_stop_srv = Arc::clone(&g_stop);
        let g_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        g_listener.set_nonblocking(true).unwrap();
        let g_port = g_listener.local_addr().unwrap().port();
        let g_srv = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            let mut page_idx = 0usize;
            while !g_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = g_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut rdr = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if rdr.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if rdr.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                g_paths_srv.lock().unwrap().push(target.clone());
                let resp = if target.contains("/history?") {
                    page_idx += 1;
                    json!({
                        "history": [],
                        "nextPageToken": format!("hp-{page_idx}"),
                        "historyId": "999"
                    })
                    .to_string()
                } else {
                    json!({ "messages": [] }).to_string()
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    )
                    .as_bytes(),
                );
            }
        });

        // 2. IMAP warm incremental server with UIDs 1..=55 and delay on 2nd fetch chunk
        let im_cmds = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let im_cmds_srv = Arc::clone(&im_cmds);
        let im_delay_chunk2 = Arc::new(AtomicBool::new(true));
        let im_delay_srv = Arc::clone(&im_delay_chunk2);
        let im_stop = Arc::new(AtomicBool::new(false));
        let im_stop_srv = Arc::clone(&im_stop);
        let im_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        im_listener.set_nonblocking(true).unwrap();
        let im_port = im_listener.local_addr().unwrap().port();
        let im_srv = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader as StdBufReader, Write};
            while !im_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = im_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK imap-warm\r\n");
                let mut fetch_seq = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    im_cmds_srv.lock().unwrap().push(cmd.to_owned());
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!("* 55 EXISTS\r\n* OK [UIDVALIDITY 88] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if let Some(after) = upper.strip_prefix("UID SEARCH UID ") {
                        let start = after
                            .split(':')
                            .next()
                            .and_then(|n| n.trim().parse::<i64>().ok())
                            .unwrap_or(1);
                        let joined = (start..=55)
                            .map(|u| u.to_string())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let _ = s.write_all(
                            format!("* SEARCH {joined}\r\n{tag} OK UID SEARCH\r\n").as_bytes(),
                        );
                    } else if let Some(after) = upper.strip_prefix("UID FETCH ") {
                        let req_spec = after.split_whitespace().next().unwrap_or("");
                        let req_uids: Vec<i64> = req_spec
                            .split(',')
                            .filter_map(|p| p.parse::<i64>().ok())
                            .collect();
                        let flags_only = upper.contains("(UID FLAGS)");
                        if !flags_only {
                            fetch_seq += 1;
                            if fetch_seq == 1 && im_delay_srv.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(60));
                            }
                        }
                        for (idx, &uid) in req_uids.iter().enumerate() {
                            if flags_only {
                                let _ = s.write_all(
                                    format!("* {} FETCH (UID {uid} FLAGS ())\r\n", idx + 1)
                                        .as_bytes(),
                                );
                            } else {
                                let hdr = format!("From: A <a@example>\r\nSubject: Msg {uid}\r\nMessage-ID: <m{uid}@ex>\r\nDate: Tue, 08 Dec 2026 10:00:00 +0000\r\n\r\n");
                                let _ = s.write_all(
                                    format!(
                                        "* {} FETCH (UID {uid} FLAGS () RFC822.SIZE 100 BODYSTRUCTURE (\"text\" \"plain\" (\"charset\" \"utf-8\") NIL NIL \"7bit\" 7 1) BODY[HEADER] {{{}}}\r\n{hdr} BODY[TEXT]<0> {{7}}\r\nPreview)\r\n",
                                        idx + 1,
                                        hdr.len()
                                    )
                                    .as_bytes(),
                                );
                            }
                        }
                        let _ = s.write_all(format!("{tag} OK UID FETCH\r\n").as_bytes());
                    } else if upper.starts_with("LIST ") {
                        let _ = s.write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                }
            }
        });

        let mut secrets = HashMap::new();
        secrets.insert(
            "g-hist".to_owned(),
            json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-gh",
                "refreshToken": "rt-gh",
                "expiresAtMs": 9_999_999_999_999_i64,
                "googleClientId": "test-cid.apps.googleusercontent.com",
                "grantedScopes": "https://www.googleapis.com/auth/gmail.modify https://mail.google.com/"
            })
            .to_string(),
        );
        secrets.insert("im-warm".to_owned(), "pw".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // Verify Gmail >10-page history.list does NOT fall through to bootstrap and keeps history_id="500"
        {
            let cfg = json!({ "gmailPort": g_port, "nowMs": 1_765_200_000_000_i64 }).to_string();
            let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
            let res = list_from_network(
                &mut host,
                &json!({ "accountId": "g-hist", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
            );
            assert_eq!(res["value"]["success"], true, "{res}");
            assert_eq!(res["value"]["data"]["initialSyncDone"], true);
            let paths = g_paths.lock().unwrap();
            assert!(
                paths.iter().filter(|p| p.contains("/history?")).count() == 10,
                "expected 10 history pages, got {paths:?}"
            );
            assert!(
                !paths.iter().any(|p| p.contains("/messages?")),
                "non-expired history.list page cap must NOT fall back to bootstrap: {paths:?}"
            );
            let db = open_mail_db(Some(&dir)).unwrap();
            assert_eq!(
                load_gmail_folder_sync_state(&db, "g-hist", "INBOX").history_id,
                "500"
            );
        }

        // Verify IMAP warm incremental deadline fetches ascending (11..=30), stops at cursor 30, then resumes 31:*
        {
            let cfg = json!({ "imapPort": im_port, "nowMs": 1_765_200_000_000_i64, "syncDeadlineMs": 40 }).to_string();
            let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
            let r1 = list_from_network(
                &mut host,
                &json!({ "accountId": "im-warm", "folderId": "INBOX", "limit": 100 }),
            );
            assert_eq!(r1["value"]["success"], true, "{r1}");
            let db = open_mail_db(Some(&dir)).unwrap();
            let cursor_after_cut: i64 = db
                .query_row(
                    "SELECT uid_cursor FROM folders WHERE account_id = 'im-warm' AND path = 'INBOX'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                cursor_after_cut, 30,
                "warm cut-off must advance cursor only to fetched max UID 30"
            );
            let count_after_cut: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = 'im-warm'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count_after_cut, 30);
        }

        im_delay_chunk2.store(false, Ordering::SeqCst);
        im_cmds.lock().unwrap().clear();
        {
            let cfg = json!({ "imapPort": im_port, "nowMs": 1_765_200_005_000_i64 }).to_string();
            let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
            let r2 = list_from_network(
                &mut host,
                &json!({ "accountId": "im-warm", "folderId": "INBOX", "limit": 100 }),
            );
            assert_eq!(r2["value"]["success"], true, "{r2}");
            assert!(
                im_cmds
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|c| c.contains("UID SEARCH UID 31:*")),
                "second warm sync must resume from UID 31:*"
            );
            let db = open_mail_db(Some(&dir)).unwrap();
            let (final_cursor, total_msgs, starred_5): (i64, i64, i64) = db
                .query_row(
                    "SELECT (SELECT uid_cursor FROM folders WHERE account_id = 'im-warm' AND path = 'INBOX'),
                            (SELECT COUNT(*) FROM messages WHERE account_id = 'im-warm'),
                            (SELECT starred FROM messages WHERE id = 'im-warm:imap:88:5')",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(final_cursor, 55);
            assert_eq!(total_msgs, 55, "all 55 UIDs must be present without gap");
            assert_eq!(
                starred_5, 1,
                "pending offline star must not be reverted by flag_updates"
            );
        }

        // Verify pending star protection in rows path as well
        {
            let mut db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            let row_5 = OwnedImapRow {
                id: "im-warm:imap:88:5".into(),
                uid: 5,
                uid_validity: 88,
                thread_id: "t5".into(),
                rfc_id: None,
                in_reply_to: None,
                subject: "Msg 5 Updated".into(),
                snippet: "s".into(),
                from_addr: "a@ex".into(),
                bare_from: "a@ex".into(),
                from_display_name: String::new(),
                to_json: "[]".into(),
                cc_json: "[]".into(),
                recipient_headers_json: "{\"replyTo\":[]}".into(),
                date_iso: "2026-12-08T10:00:00Z".into(),
                list_sort_ts: 1005,
                unread: false,
                starred: false,
                is_draft: false,
                text_body: "Updated".into(),
                html_body: None,
                has_attachments: false,
                attachments_json: "[]".into(),
                body_complete: true,
                list_unsubscribe_json: None,
                decoded_attachments: Vec::new(),
            };
            reconcile_imap_folder_sync_detailed(
                &mut db,
                "im-warm",
                "INBOX",
                55,
                88,
                88,
                false,
                &HashSet::new(),
                &[row_5],
                &[],
                &[],
                false,
                Some(true),
                1_765_200_010_000,
            )
            .unwrap();
            let (subj_5, starred_5): (String, i64) = db
                .query_row(
                    "SELECT subject, starred FROM messages WHERE id = 'im-warm:imap:88:5'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(subj_5, "Msg 5 Updated");
            assert_eq!(
                starred_5, 1,
                "pending offline star must not be reverted by rows reconciliation"
            );
        }

        g_stop.store(true, Ordering::SeqCst);
        im_stop.store(true, Ordering::SeqCst);
        g_srv.join().unwrap();
        im_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn imap_idle_detects_new_mail_renew_unsupported_and_cancel() {
        use std::io::{BufRead, BufReader as SyncBufReader, Write as _};
        use std::net::{Ipv4Addr, TcpListener};

        let dir = std::env::temp_dir().join(format!("morrow-w3s4-idle-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('im-idle', 'u@example.test', 'u@example.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'password', 'imap');",
            )
            .unwrap();
        }
        let mut secrets = HashMap::new();
        secrets.insert("im-idle".to_owned(), "pw".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };

        // Scenario 1: Server supports IDLE and pushes * 3 EXISTS.
        let listener1 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port1 = listener1.local_addr().unwrap().port();
        let srv1 = std::thread::spawn(move || {
            let (stream, _) = listener1.accept().unwrap();
            let mut rd = SyncBufReader::new(stream.try_clone().unwrap());
            let mut wr = stream;
            let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
            let mut line = String::new();
            let mut idle_tag = "A003".to_owned();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let t = line.trim();
                let tag = t.split_whitespace().next().unwrap_or("A001");
                if t.contains("LOGIN") || t.contains("SELECT") {
                    let _ = wr.write_all(format!("{tag} OK done\r\n").as_bytes());
                } else if t.ends_with("IDLE") {
                    idle_tag = tag.to_owned();
                    let _ = wr.write_all(b"+ idling\r\n");
                    let _ = wr.flush();
                    std::thread::sleep(Duration::from_millis(20));
                    let _ = wr.write_all(b"* 3 EXISTS\r\n");
                } else if t == "DONE" {
                    let _ = wr.write_all(format!("{idle_tag} OK IDLE terminated\r\n").as_bytes());
                } else if t.contains("LOGOUT") {
                    let _ = wr.write_all(format!("{tag} OK bye\r\n").as_bytes());
                    break;
                }
                let _ = wr.flush();
                line.clear();
            }
        });
        {
            let cfg = json!({ "imapPort": port1 }).to_string();
            let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
            let target = prepare_imap_idle_target(&mut host, "im-idle", None).unwrap();
            let rt = tokio_rt().unwrap();
            let cancel = ImapIdleCancelHandle::default();
            let reason = rt.block_on(run_imap_inbox_idle_once(&target, 5_000, &cancel));
            assert_eq!(reason, ImapIdleStopReason::MailArrived);
        }
        srv1.join().unwrap();

        // Scenario 2: Server does not advertise IDLE -> Unsupported.
        let listener2 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let srv2 = std::thread::spawn(move || {
            let (stream, _) = listener2.accept().unwrap();
            let mut rd = SyncBufReader::new(stream.try_clone().unwrap());
            let mut wr = stream;
            let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let t = line.trim();
                let tag = t.split_whitespace().next().unwrap_or("A001");
                if t.contains("CAPABILITY") {
                    let _ = wr.write_all(b"* CAPABILITY IMAP4rev1\r\n");
                    let _ = wr.write_all(format!("{tag} OK cap\r\n").as_bytes());
                } else if t.contains("LOGIN") {
                    let _ = wr.write_all(format!("{tag} OK done\r\n").as_bytes());
                } else if t.contains("LOGOUT") {
                    let _ = wr.write_all(format!("{tag} OK bye\r\n").as_bytes());
                    break;
                }
                let _ = wr.flush();
                line.clear();
            }
        });
        {
            let cfg = json!({ "imapPort": port2 }).to_string();
            let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
            let target = prepare_imap_idle_target(&mut host, "im-idle", None).unwrap();
            let rt = tokio_rt().unwrap();
            let cancel = ImapIdleCancelHandle::default();
            let reason = rt.block_on(run_imap_inbox_idle_once(&target, 5_000, &cancel));
            assert_eq!(reason, ImapIdleStopReason::Unsupported);
        }
        srv2.join().unwrap();

        // Scenario 3: RenewTimeout triggers clean DONE + LOGOUT.
        let listener3 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port3 = listener3.local_addr().unwrap().port();
        let srv3 = std::thread::spawn(move || {
            let (stream, _) = listener3.accept().unwrap();
            let mut rd = SyncBufReader::new(stream.try_clone().unwrap());
            let mut wr = stream;
            let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
            let mut line = String::new();
            let mut idle_tag = "A003".to_owned();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let t = line.trim();
                let tag = t.split_whitespace().next().unwrap_or("A001");
                if t.contains("LOGIN") || t.contains("SELECT") {
                    let _ = wr.write_all(format!("{tag} OK done\r\n").as_bytes());
                } else if t.ends_with("IDLE") {
                    idle_tag = tag.to_owned();
                    let _ = wr.write_all(b"+ idling\r\n");
                } else if t == "DONE" {
                    let _ = wr.write_all(format!("{idle_tag} OK IDLE terminated\r\n").as_bytes());
                } else if t.contains("LOGOUT") {
                    let _ = wr.write_all(format!("{tag} OK bye\r\n").as_bytes());
                    break;
                }
                let _ = wr.flush();
                line.clear();
            }
        });
        {
            let cfg = json!({ "imapPort": port3 }).to_string();
            let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
            let target = prepare_imap_idle_target(&mut host, "im-idle", None).unwrap();
            let rt = tokio_rt().unwrap();
            let cancel = ImapIdleCancelHandle::default();
            let reason = rt.block_on(run_imap_inbox_idle_once(&target, 120, &cancel));
            assert_eq!(reason, ImapIdleStopReason::RenewTimeout);
        }
        srv3.join().unwrap();

        // Scenario 4: Pre-cancelled handle returns Cancelled immediately.
        {
            let rt = tokio_rt().unwrap();
            let cancel = ImapIdleCancelHandle::default();
            cancel.cancel();
            let target = ImapIdleTarget {
                account_id: "im-idle".to_owned(),
                imap_host: "127.0.0.1".to_owned(),
                effective_port: port3,
                configured_port: port3,
                imap_tls: false,
                is_loopback: true,
                is_oauth2: false,
                auth_cmd: "A001 LOGIN u pw\r\n".to_owned(),
                used_oauth_token: None,
            };
            let started = std::time::Instant::now();
            let reason = rt.block_on(run_imap_inbox_idle_once(&target, 60_000, &cancel));
            assert_eq!(reason, ImapIdleStopReason::Cancelled);
            assert!(started.elapsed() < Duration::from_secs(1));
        }

        // Scenario 5: Mid-SELECT and mid-IDLE cancellation wake without waiting for timeouts.
        {
            let listener5 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port5 = listener5.local_addr().unwrap().port();
            let (entered_select_tx, entered_select_rx) = std::sync::mpsc::channel::<()>();
            let (entered_idle_tx, entered_idle_rx) = std::sync::mpsc::channel::<()>();
            let srv5 = std::thread::spawn(move || {
                // Connection A: stall during SELECT
                {
                    let (stream, _) = listener5.accept().unwrap();
                    let mut rd = SyncBufReader::new(stream.try_clone().unwrap());
                    let mut wr = stream;
                    let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
                    let _ = wr.flush();
                    let mut line = String::new();
                    while rd.read_line(&mut line).unwrap_or(0) > 0 {
                        let t = line.trim();
                        let tag = t.split_whitespace().next().unwrap_or("A001");
                        if t.contains("LOGIN") {
                            let _ = wr.write_all(format!("{tag} OK done\r\n").as_bytes());
                            let _ = wr.flush();
                        } else if t.contains("SELECT") {
                            let _ = entered_select_tx.send(());
                            break;
                        }
                        line.clear();
                    }
                }
                // Connection B: stall inside IDLE after + idling
                {
                    let (stream, _) = listener5.accept().unwrap();
                    let mut rd = SyncBufReader::new(stream.try_clone().unwrap());
                    let mut wr = stream;
                    let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
                    let _ = wr.flush();
                    let mut line = String::new();
                    let mut idle_tag = "A003".to_owned();
                    while rd.read_line(&mut line).unwrap_or(0) > 0 {
                        let t = line.trim();
                        let tag = t.split_whitespace().next().unwrap_or("A001");
                        if t.contains("LOGIN") || t.contains("SELECT") {
                            let _ = wr.write_all(format!("{tag} OK done\r\n").as_bytes());
                        } else if t.ends_with("IDLE") {
                            idle_tag = tag.to_owned();
                            let _ = wr.write_all(b"+ idling\r\n");
                            let _ = wr.flush();
                            let _ = entered_idle_tx.send(());
                        } else if t == "DONE" {
                            let _ = wr
                                .write_all(format!("{idle_tag} OK IDLE terminated\r\n").as_bytes());
                        } else if t.contains("LOGOUT") {
                            let _ = wr.write_all(format!("{tag} OK bye\r\n").as_bytes());
                            break;
                        }
                        let _ = wr.flush();
                        line.clear();
                    }
                }
            });

            let cfg = json!({ "imapPort": port5 }).to_string();
            let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
            let target = prepare_imap_idle_target(&mut host, "im-idle", None).unwrap();
            let rt = tokio_rt().unwrap();

            // Cancel mid-SELECT
            let cancel_sel = ImapIdleCancelHandle::default();
            let cancel_sel_bg = cancel_sel.clone();
            let trigger_sel = std::thread::spawn(move || {
                entered_select_rx.recv().unwrap();
                cancel_sel_bg.cancel();
            });
            let started_sel = std::time::Instant::now();
            let reason_sel = rt.block_on(run_imap_inbox_idle_once(&target, 60_000, &cancel_sel));
            trigger_sel.join().unwrap();
            assert_eq!(reason_sel, ImapIdleStopReason::Cancelled);
            assert!(started_sel.elapsed() < Duration::from_secs(2));

            // Cancel mid-IDLE (race-free cancelled() future)
            let cancel_idle = ImapIdleCancelHandle::default();
            let cancel_idle_bg = cancel_idle.clone();
            let trigger_idle = std::thread::spawn(move || {
                entered_idle_rx.recv().unwrap();
                std::thread::sleep(Duration::from_millis(15));
                cancel_idle_bg.cancel();
            });
            let started_idle = std::time::Instant::now();
            let reason_idle = rt.block_on(run_imap_inbox_idle_once(&target, 60_000, &cancel_idle));
            trigger_idle.join().unwrap();
            assert_eq!(reason_idle, ImapIdleStopReason::Cancelled);
            assert!(started_idle.elapsed() < Duration::from_secs(2));

            srv5.join().unwrap();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gmail_background_history_pagination_resumes_across_ticks() {
        use std::io::{BufRead as _, BufReader as StdBufReader, Write as _};
        let dir = std::env::temp_dir().join(format!("morrow-w3s4-ghist-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"test-cid.apps.googleusercontent.com","client_secret":"test-sec","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token"}}"#,
        )
        .unwrap();
        {
            let mut db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER DEFAULT 0, unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0, synced_at INTEGER, uid_cursor INTEGER DEFAULT 0, initial_sync_done INTEGER DEFAULT 1, PRIMARY KEY (account_id, path));
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 0, body_warning TEXT, gmail_id TEXT, has_body INTEGER);",
            )
            .unwrap();
            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "g-bg",
                    email: "bg@gmail.test",
                    username: "bg@gmail.test",
                    profile: "gmail",
                    imap_host: "",
                    imap_port: 0,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "oauth2",
                    mail_transport: "gmail_api",
                    display_name: Some("BG"),
                    created_at: 1000,
                },
                Some(&[(
                    "INBOX".to_owned(),
                    "Inbox".to_owned(),
                    Some("inbox".to_owned()),
                    Some("INBOX".to_owned()),
                )]),
                true,
            )
            .unwrap();
            save_gmail_folder_sync_state(
                &db,
                "g-bg",
                "INBOX",
                &crate::storage::GmailFolderSyncState {
                    page_token: String::new(),
                    history_id: "500".to_owned(),
                    initial_sync_done: true,
                    horizon_days: Some(30),
                    has_stored_horizon: true,
                },
                1000,
            );
        }

        let req_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let req_paths_srv = Arc::clone(&req_paths);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut rdr = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if rdr.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if rdr.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                req_paths_srv.lock().unwrap().push(target.clone());
                let body = if target.contains("/history?") {
                    if target.contains("pageToken=hp-page2") {
                        json!({
                            "history": [{
                                "id": "650",
                                "messagesAdded": [{ "message": { "id": "gm-p2", "labelIds": ["INBOX", "UNREAD"] } }]
                            }],
                            "historyId": "650"
                        })
                        .to_string()
                    } else {
                        json!({
                            "history": [{
                                "id": "550",
                                "messagesAdded": [{ "message": { "id": "gm-p1", "labelIds": ["INBOX", "UNREAD"] } }]
                            }],
                            "nextPageToken": "hp-page2",
                            "historyId": "650"
                        })
                        .to_string()
                    }
                } else if target.contains("/messages/gm-p1") {
                    json!({
                        "id": "gm-p1",
                        "threadId": "t-p1",
                        "labelIds": ["INBOX", "UNREAD"],
                        "internalDate": "1765200001000",
                        "snippet": "Page 1",
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": "Page 1 Msg" },
                                { "name": "From", "value": "Alice <a@example.invalid>" },
                                { "name": "Date", "value": "Tue, 09 Dec 2026 05:00:01 +0000" }
                            ]
                        }
                    })
                    .to_string()
                } else if target.contains("/messages/gm-p2") {
                    json!({
                        "id": "gm-p2",
                        "threadId": "t-p2",
                        "labelIds": ["INBOX", "UNREAD"],
                        "internalDate": "1765200002000",
                        "snippet": "Page 2",
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": "Page 2 Msg" },
                                { "name": "From", "value": "Bob <b@example.invalid>" },
                                { "name": "Date", "value": "Tue, 09 Dec 2026 05:00:02 +0000" }
                            ]
                        }
                    })
                    .to_string()
                } else {
                    json!({ "messages": [] }).to_string()
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let mut secrets = HashMap::new();
        secrets.insert(
            "g-bg".to_owned(),
            json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-bg",
                "refreshToken": "rt-bg",
                "expiresAtMs": 9_999_999_999_999_i64,
                "googleClientId": "test-cid.apps.googleusercontent.com",
                "grantedScopes": "https://www.googleapis.com/auth/gmail.modify"
            })
            .to_string(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);
        let cfg = json!({ "gmailPort": port, "nowMs": 1_765_200_010_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        // Tick 1 (background: true): processes page 1, persists nextPageToken = "hp-page2", keeps history_id = "500".
        let r1 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-bg", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50, "background": true }),
        );
        assert_eq!(r1["value"]["success"], true, "{r1}");
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            assert!(crate::storage::is_folder_initial_sync_done(
                &db, "g-bg", "INBOX"
            ));
            let st1 = load_gmail_folder_sync_state(&db, "g-bg", "INBOX");
            assert_eq!(st1.history_id, "500");
            assert_eq!(st1.page_token, "hp-page2");
            assert!(st1.initial_sync_done);
            let cnt1: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = 'g-bg'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cnt1, 1);
        }

        // Tick 2 (background: true): resumes with pageToken=hp-page2, clears page_token, advances history_id to "650".
        let r2 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-bg", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50, "background": true }),
        );
        assert_eq!(r2["value"]["success"], true, "{r2}");
        {
            let paths = req_paths.lock().unwrap();
            assert!(
                paths.iter().any(|p| p.contains("pageToken=hp-page2")),
                "tick 2 must resume from saved pageToken: {paths:?}"
            );
            let db = open_mail_db(Some(&dir)).unwrap();
            let st2 = load_gmail_folder_sync_state(&db, "g-bg", "INBOX");
            assert_eq!(st2.history_id, "650");
            assert_eq!(st2.page_token, "");
            assert!(st2.initial_sync_done);
            let cnt2: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = 'g-bg'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cnt2, 2);
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rf_s2_gmail_sync_headers_drafts_and_cid_inline_images() {
        use std::io::Write as _;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-rfs2-gmail-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"test-cid.apps.googleusercontent.com","client_secret":"test-sec","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token"}}"#,
        )
        .unwrap();
        {
            let db = init_test_mail_db(&dir);
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, auth_kind, mail_transport, created_at, gmail_generation)
                 VALUES ('g-rfs2', 'owner@ex.test', 'owner@ex.test', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 'oauth2', 'gmail_api', 100, 1);
                 INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
                 ('g-rfs2', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                 ('g-rfs2', 'Drafts', 'Drafts', 'drafts', 'DRAFT');",
            )
            .unwrap();
        }

        let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\nPNGDATA";
        let svg_bytes: &[u8] = b"<svg><script>alert(1)</script></svg>";
        let huge_bytes = vec![0x41u8; MAX_INLINE_CID_IMAGE_BYTES + 16];
        let png_b64url = URL_SAFE_NO_PAD.encode(png_bytes);
        let svg_b64url = URL_SAFE_NO_PAD.encode(svg_bytes);
        let huge_b64url = URL_SAFE_NO_PAD.encode(&huge_bytes);
        let jpg_bytes: &[u8] = b"\xff\xd8\xff\xe0JPGDATA";
        let jpg_b64url = URL_SAFE_NO_PAD.encode(jpg_bytes);

        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let (req_line, _) = read_http_req_raw(&mut s);
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let body = if target.contains("labelIds=INBOX") {
                    json!({ "messages": [{ "id": "gm-reply" }, { "id": "gm-plain" }] }).to_string()
                } else if target.contains("labelIds=DRAFT") {
                    json!({ "messages": [{ "id": "gm-draft" }, { "id": "gm-pending" }] })
                        .to_string()
                } else if target.contains("/messages/gm-reply") {
                    json!({
                        "id": "gm-reply",
                        "threadId": "thr-1",
                        "historyId": "10",
                        "labelIds": ["INBOX", "UNREAD"],
                        "snippet": "Hello reply",
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": "Re: Budget" },
                                { "name": "From", "value": "Alice <alice@ex.test>" },
                                { "name": "To", "value": "owner+alias@ex.test" },
                                { "name": "Cc", "value": "Bob <bob@ex.test>, carol@ex.test" },
                                { "name": "Reply-To", "value": "Support Team <support@ex.test>" },
                                { "name": "In-Reply-To", "value": "<root@ex.test>" },
                                { "name": "Delivered-To", "value": "owner+alias@ex.test" },
                                { "name": "X-Original-To", "value": "orig@ex.test" },
                                { "name": "Envelope-To", "value": "env@ex.test" },
                                { "name": "List-Post", "value": "<mailto:list@ex.test>" },
                                { "name": "Followup-To", "value": "followup@ex.test" },
                                { "name": "Date", "value": "Wed, 09 Dec 2026 06:00:00 +0000" }
                            ]
                        }
                    })
                    .to_string()
                } else if target.contains("/messages/gm-plain") {
                    json!({
                        "id": "gm-plain",
                        "threadId": "thr-2",
                        "historyId": "10",
                        "labelIds": ["INBOX"],
                        "snippet": "No reply-to",
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": "Plain" },
                                { "name": "From", "value": "bob@ex.test" },
                                { "name": "To", "value": "owner@ex.test" }
                            ]
                        }
                    })
                    .to_string()
                } else if target.contains("/messages/gm-draft/attachments/att-jpg") {
                    json!({ "data": jpg_b64url, "size": jpg_bytes.len() }).to_string()
                } else if target.contains("/messages/gm-draft") {
                    let html = "<p>Draft</p><img src=\"cid:logo@ex.test\"><img src=\"cid:attimg@ex.test\"><img src=\"cid:badsvg@ex.test\"><img src=\"cid:huge@ex.test\">";
                    json!({
                        "id": "gm-draft",
                        "threadId": "thr-d",
                        "historyId": "10",
                        "labelIds": ["DRAFT"],
                        "snippet": "Draft snippet",
                        "payload": {
                            "mimeType": "multipart/related",
                            "headers": [
                                { "name": "Subject", "value": "Server Draft" },
                                { "name": "From", "value": "owner@ex.test" },
                                { "name": "To", "value": "dest@ex.test" },
                                { "name": "Cc", "value": "ccdraft@ex.test" },
                                { "name": "In-Reply-To", "value": "<dparent@ex.test>" }
                            ],
                            "parts": [
                                {
                                    "partId": "0",
                                    "mimeType": "text/html",
                                    "body": { "data": URL_SAFE_NO_PAD.encode(html.as_bytes()), "size": html.len() }
                                },
                                {
                                    "partId": "1",
                                    "mimeType": "image/png",
                                    "headers": [{ "name": "Content-ID", "value": "<logo@ex.test>" }],
                                    "body": { "data": png_b64url, "size": png_bytes.len() }
                                },
                                {
                                    "partId": "2",
                                    "mimeType": "image/jpeg",
                                    "headers": [
                                        { "name": "Content-ID", "value": "<attimg@ex.test>" },
                                        { "name": "Content-Disposition", "value": "inline" }
                                    ],
                                    "body": { "attachmentId": "att-jpg", "size": jpg_bytes.len() }
                                },
                                {
                                    "partId": "3",
                                    "mimeType": "image/svg+xml",
                                    "headers": [{ "name": "Content-ID", "value": "<badsvg@ex.test>" }],
                                    "body": { "data": svg_b64url, "size": svg_bytes.len() }
                                },
                                {
                                    "partId": "4",
                                    "mimeType": "image/png",
                                    "headers": [{ "name": "Content-ID", "value": "<huge@ex.test>" }],
                                    "body": { "data": huge_b64url, "size": huge_bytes.len() }
                                }
                            ]
                        }
                    })
                    .to_string()
                } else if target.contains("/messages/gm-pending") {
                    json!({
                        "id": "gm-pending",
                        "threadId": "thr-p",
                        "historyId": "10",
                        "labelIds": ["DRAFT"],
                        "snippet": "Remote stale",
                        "payload": {
                            "headers": [{ "name": "Subject", "value": "Remote Stale" }]
                        }
                    })
                    .to_string()
                } else {
                    json!({ "messages": [] }).to_string()
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        // Pre-seed a local pending draft that must NOT be overwritten by Gmail sync
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, is_draft, draft_pending, gmail_id)
                 VALUES ('g-rfs2:Drafts:gm-pending', 'g-rfs2', 'Drafts', 1, 1, 'thr-p', 'Local Pending Draft', 'local', 'owner@ex.test', '[]', '2026-12-09T00:00:00Z', 100, 1, 1, 'gm-pending')",
                [],
            )
            .unwrap();
        }

        let mut secrets = HashMap::new();
        secrets.insert(
            "g-rfs2".to_owned(),
            json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-rfs2",
                "refreshToken": "rt-rfs2",
                "expiresAtMs": 9_999_999_999_999_i64,
                "googleClientId": "test-cid.apps.googleusercontent.com",
                "grantedScopes": "https://www.googleapis.com/auth/gmail.modify"
            })
            .to_string(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);
        let cfg = json!({ "gmailPort": port, "nowMs": 1_765_200_020_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let r_inbox = list_from_network(
            &mut host,
            &json!({ "accountId": "g-rfs2", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r_inbox["value"]["success"], true, "{r_inbox}");
        let r_drafts = list_from_network(
            &mut host,
            &json!({ "accountId": "g-rfs2", "folderId": "Drafts", "limit": 50 }),
        );
        assert_eq!(r_drafts["value"]["success"], true, "{r_drafts}");

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let (rh_raw, cc_raw, irt, is_draft): (Option<String>, String, Option<String>, i64) = db
                .query_row(
                    "SELECT recipient_headers_json, cc_json, in_reply_to, is_draft FROM messages WHERE gmail_id = 'gm-reply'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            let rh: Value =
                serde_json::from_str(&rh_raw.expect("recipient_headers_json must be set")).unwrap();
            assert_eq!(rh["replyTo"][0]["address"], "support@ex.test");
            assert_eq!(rh["replyTo"][0]["name"], "Support Team");
            assert_eq!(rh["deliveredTo"], json!(["owner+alias@ex.test"]));
            assert_eq!(rh["originalTo"], json!(["orig@ex.test"]));
            assert_eq!(rh["envelopeTo"], json!(["env@ex.test"]));
            assert_eq!(rh["listPost"], json!(["list@ex.test"]));
            assert_eq!(rh["followupTo"], json!(["followup@ex.test"]));
            assert_eq!(cc_raw, "[\"Bob <bob@ex.test>\",\"carol@ex.test\"]");
            assert_eq!(irt.as_deref(), Some("<root@ex.test>"));
            assert_eq!(is_draft, 0);

            let plain_rh_raw: Option<String> = db
                .query_row(
                    "SELECT recipient_headers_json FROM messages WHERE gmail_id = 'gm-plain'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let plain_rh: Value = serde_json::from_str(&plain_rh_raw.unwrap()).unwrap();
            assert_eq!(plain_rh["replyTo"], json!([]));

            let (d_draft, d_pend): (i64, i64) = db
                .query_row(
                    "SELECT is_draft, draft_pending FROM messages WHERE gmail_id = 'gm-draft'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((d_draft, d_pend), (1, 0));

            let pend_subj: String = db
                .query_row(
                    "SELECT subject FROM messages WHERE gmail_id = 'gm-pending'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(pend_subj, "Local Pending Draft");
        }

        // fetch_full_email_body on server draft (is_draft=1, draft_pending=0) MUST succeed and inline PNG/JPG cid: while blocking SVG & >1MiB
        let draft_id = "g-rfs2:Drafts:gm-draft";
        fetch_full_email_body(&mut host, "g-rfs2", draft_id, MAX_ON_DEMAND_BODY_BYTES).unwrap();
        let pending_err = fetch_full_email_body(
            &mut host,
            "g-rfs2",
            "g-rfs2:Drafts:gm-pending",
            MAX_ON_DEMAND_BODY_BYTES,
        );
        assert!(pending_err.is_err(), "draft_pending=1 must remain blocked");

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let (html_opt, cc_raw, irt, comp): (Option<String>, String, Option<String>, i64) = db
                .query_row(
                    "SELECT html_body, cc_json, in_reply_to, body_complete FROM messages WHERE id = ?1",
                    [draft_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            let html = html_opt.expect("server draft HTML must be fetched");
            let expected_png = format!("data:image/png;base64,{}", BASE64_STD.encode(png_bytes));
            let expected_jpg = format!("data:image/jpeg;base64,{}", BASE64_STD.encode(jpg_bytes));
            assert!(
                html.contains(&expected_png),
                "PNG cid must be inlined: {html}"
            );
            assert!(
                html.contains(&expected_jpg),
                "JPG attachmentId cid must be inlined: {html}"
            );
            assert!(
                !html.contains("data:image/svg+xml"),
                "SVG must never be inlined: {html}"
            );
            assert!(
                html.contains("cid:badsvg@ex.test"),
                "SVG cid stays unreplaced"
            );
            assert!(
                html.contains("cid:huge@ex.test"),
                ">1 MiB image stays unreplaced"
            );
            assert_eq!(cc_raw, "[\"ccdraft@ex.test\"]");
            assert_eq!(irt.as_deref(), Some("<dparent@ex.test>"));
            assert_eq!(comp, 1);
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rf_s2_imap_sync_headers_drafts_v214_selfheal_and_cid_fetch() {
        use std::io::{BufRead as _, Write as _};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-rfs2-imap-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        {
            let db = init_test_mail_db(&dir);
            db.execute_batch(&format!(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, auth_kind, mail_transport, created_at)
                 VALUES ('im-rfs2', 'owner@ex.test', 'owner@ex.test', 'custom', '127.0.0.1', {port}, 0, '127.0.0.1', 587, 0, 'password', 'imap', 100);
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES
                 ('im-rfs2', 'INBOX', 'Inbox', 'inbox', 50),
                 ('im-rfs2', 'Drafts', 'Drafts', 'drafts', 60);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, date_iso, list_sort_ts, text_body, html_body, body_complete, draft_pending)
                 VALUES ('im-rfs2:imap:50:10', 'im-rfs2', 'INBOX', 10, 50, 't10', 'Old v214', 'snip', '2026-12-09T06:10:00Z', 1765260600000, 'snip', NULL, 1, 0);"
            ))
            .unwrap();
        }

        let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\nIMAPPNG";
        let png_b64 = BASE64_STD.encode(png_bytes);
        let svg_b64 = BASE64_STD.encode(b"<svg/>");
        let full_inbox_mime = format!(
            "From: Sender <sender@ex.test>\r\n\
             To: owner@ex.test\r\n\
             Cc: cc1@ex.test\r\n\
             Reply-To: Replies <reply@ex.test>\r\n\
             In-Reply-To: <parent10@ex.test>\r\n\
             Delivered-To: alias@ex.test\r\n\
             Subject: Old v214\r\n\
             Date: Wed, 09 Dec 2026 06:10:00 +0000\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/related; boundary=\"b10\"\r\n\
             \r\n\
             --b10\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             \r\n\
             <p>Healed</p><img src=\"cid:imlogo@ex.test\"><img src=\"cid:imsvg@ex.test\">\r\n\
             --b10\r\n\
             Content-Type: image/png\r\n\
             Content-Transfer-Encoding: base64\r\n\
             Content-ID: <imlogo@ex.test>\r\n\
             \r\n\
             {png_b64}\r\n\
             --b10\r\n\
             Content-Type: image/svg+xml\r\n\
             Content-Transfer-Encoding: base64\r\n\
             Content-ID: <imsvg@ex.test>\r\n\
             \r\n\
             {svg_b64}\r\n\
             --b10--\r\n"
        );
        let draft_hdrs = "From: owner@ex.test\r\nTo: dest@ex.test\r\nCc: cc-draft@ex.test\r\nSubject: IMAP Draft\r\nDate: Wed, 09 Dec 2026 06:12:00 +0000\r\n\r\n";
        let draft_body_snip = "Draft snippet";
        let full_draft_mime = "From: owner@ex.test\r\nTo: dest@ex.test\r\nCc: cc-draft@ex.test\r\nSubject: IMAP Draft\r\nDate: Wed, 09 Dec 2026 06:12:00 +0000\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Full IMAP Draft</p>\r\n";

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            let mut selected = String::new();
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let mut rdr = std::io::BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tr = line.trim();
                    let mut parts = tr.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT") {
                        if rest.contains("Drafts") {
                            selected = "Drafts".to_owned();
                            let _ = s.write_all(
                                format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 60] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                    .as_bytes(),
                            );
                        } else {
                            selected = "INBOX".to_owned();
                            let _ = s.write_all(
                                format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 50] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                    .as_bytes(),
                            );
                        }
                    } else if upper.starts_with("UID SEARCH") {
                        if selected == "Drafts" {
                            let _ = s.write_all(
                                format!("* SEARCH 20\r\n{tag} OK SEARCH\r\n").as_bytes(),
                            );
                        } else {
                            let _ = s.write_all(
                                format!("* SEARCH 10\r\n{tag} OK SEARCH\r\n").as_bytes(),
                            );
                        }
                    } else if upper.starts_with("UID FETCH") && upper.contains("BODY.PEEK[]") {
                        if selected == "Drafts" {
                            let _ = s.write_all(
                                format!(
                                    "* 1 FETCH (UID 20 FLAGS (\\Seen \\Draft) RFC822.SIZE {} BODY[] {{{}}}\r\n{full_draft_mime})\r\n{tag} OK FETCH\r\n",
                                    full_draft_mime.len(),
                                    full_draft_mime.len()
                                )
                                .as_bytes(),
                            );
                        } else {
                            let _ = s.write_all(
                                format!(
                                    "* 1 FETCH (UID 10 FLAGS (\\Seen) RFC822.SIZE {} BODY[] {{{}}}\r\n{full_inbox_mime})\r\n{tag} OK FETCH\r\n",
                                    full_inbox_mime.len(),
                                    full_inbox_mime.len()
                                )
                                .as_bytes(),
                            );
                        }
                    } else if upper.starts_with("UID FETCH") && upper.contains("BODY.PEEK[HEADER]")
                    {
                        if selected == "Drafts" {
                            let _ = s.write_all(
                                format!(
                                    "* 1 FETCH (UID 20 FLAGS (\\Seen \\Draft) RFC822.SIZE 500 BODY[HEADER] {{{}}}\r\n{draft_hdrs} BODY[TEXT]<0> {{{}}}\r\n{draft_body_snip})\r\n{tag} OK FETCH\r\n",
                                    draft_hdrs.len(),
                                    draft_body_snip.len()
                                )
                                .as_bytes(),
                            );
                        } else {
                            let hdr = "From: Sender <sender@ex.test>\r\nSubject: Old v214\r\n\r\n";
                            let txt = "snip";
                            let _ = s.write_all(
                                format!(
                                    "* 1 FETCH (UID 10 FLAGS (\\Seen) RFC822.SIZE 500 BODY[HEADER] {{{}}}\r\n{hdr} BODY[TEXT]<0> {{{}}}\r\n{txt})\r\n{tag} OK FETCH\r\n",
                                    hdr.len(),
                                    txt.len()
                                )
                                .as_bytes(),
                            );
                        }
                    } else if upper.starts_with("UID FETCH") && upper.contains("FLAGS") {
                        if selected == "Drafts" {
                            let _ = s.write_all(
                                format!(
                                    "* 1 FETCH (UID 20 FLAGS (\\Seen \\Draft))\r\n{tag} OK FETCH\r\n"
                                )
                                .as_bytes(),
                            );
                        } else {
                            let _ = s.write_all(
                                format!("* 1 FETCH (UID 10 FLAGS (\\Seen))\r\n{tag} OK FETCH\r\n")
                                    .as_bytes(),
                            );
                        }
                    } else if upper.starts_with("LIST") {
                        let _ = s.write_all(
                            format!("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren \\Drafts) \"/\" \"Drafts\"\r\n{tag} OK LIST\r\n").as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let mut secrets = HashMap::new();
        secrets.insert(
            "im-rfs2".to_owned(),
            json!({ "provider": "imap", "password": "pw" }).to_string(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);
        let cfg = json!({ "imapPort": port, "nowMs": 1_765_200_030_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        // 1. Sync INBOX: v2.1.4 poisoned row resets body_complete=0 (while sync updates headers too)
        // First verify ensure_messages_sync_columns via sync resets body_complete=0 before full fetch
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            ensure_messages_sync_columns(&db);
            let comp_after_heal: i64 = db
                .query_row(
                    "SELECT body_complete FROM messages WHERE id = 'im-rfs2:imap:50:10'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                comp_after_heal, 0,
                "v2.1.4 IMAP row must reset to body_complete=0"
            );
        }
        let r_drafts1 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-rfs2", "folderId": "Drafts", "limit": 50 }),
        );
        assert_eq!(r_drafts1["value"]["success"], true, "{r_drafts1}");
        assert_eq!(
            r_drafts1["value"]["data"]["sync"]["state"], "done",
            "{r_drafts1}"
        );
        // Re-sync Drafts to verify server draft (`is_draft = 1, draft_pending = 0`) is NOT duplicated!
        let r_drafts2 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-rfs2", "folderId": "Drafts", "limit": 50 }),
        );
        assert_eq!(r_drafts2["value"]["success"], true, "{r_drafts2}");
        assert_eq!(
            r_drafts2["value"]["data"]["sync"]["state"], "done",
            "{r_drafts2}"
        );

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let (draft_cnt, is_draft_val): (i64, i64) = db
                .query_row(
                    "SELECT COUNT(*), MAX(is_draft) FROM messages WHERE account_id = 'im-rfs2' AND folder_path = 'Drafts'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                draft_cnt, 1,
                "re-syncing IMAP Drafts must not duplicate rows"
            );
            assert_eq!(is_draft_val, 1);
        }

        // 2. fetch_full_email_body heals the v2.1.4 INBOX row with HTML, cid: PNG (no SVG), Reply-To, Cc, In-Reply-To
        fetch_full_email_body(
            &mut host,
            "im-rfs2",
            "im-rfs2:imap:50:10",
            MAX_ON_DEMAND_BODY_BYTES,
        )
        .unwrap();
        // Also fetch full HTML for the IMAP server draft (`is_draft = 1, draft_pending = 0`)
        fetch_full_email_body(
            &mut host,
            "im-rfs2",
            "im-rfs2:imap:Drafts:60:20",
            MAX_ON_DEMAND_BODY_BYTES,
        )
        .unwrap();

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let (html_opt, cc_raw, irt, rh_raw, comp): (Option<String>, String, Option<String>, Option<String>, i64) = db
                .query_row(
                    "SELECT html_body, cc_json, in_reply_to, recipient_headers_json, body_complete FROM messages WHERE id = 'im-rfs2:imap:50:10'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap();
            let html = html_opt.unwrap();
            let expected_png = format!("data:image/png;base64,{}", BASE64_STD.encode(png_bytes));
            assert!(
                html.contains(&expected_png),
                "IMAP cid: PNG must inline: {html}"
            );
            assert!(
                !html.contains("data:image/svg+xml"),
                "IMAP cid: SVG must be skipped"
            );
            assert_eq!(cc_raw, "[\"cc1@ex.test\"]");
            assert_eq!(irt.as_deref(), Some("<parent10@ex.test>"));
            let rh: Value = serde_json::from_str(&rh_raw.unwrap()).unwrap();
            assert_eq!(rh["replyTo"][0]["address"], "reply@ex.test");
            assert_eq!(rh["deliveredTo"], json!(["alias@ex.test"]));
            assert_eq!(comp, 1);

            let (draft_html, draft_comp): (Option<String>, i64) = db
                .query_row(
                    "SELECT html_body, body_complete FROM messages WHERE id = 'im-rfs2:imap:Drafts:60:20'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                draft_html.as_deref().map(str::trim),
                Some("<p>Full IMAP Draft</p>")
            );
            assert_eq!(draft_comp, 1);
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w2_2_imap_first_sync_cid_c7_attachments_unsub_and_draft_remote_sync() {
        use std::io::{BufRead as _, Write as _};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w22-engine-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"test-cid.apps.googleusercontent.com","client_secret":"test-sec","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token"}}"#,
        )
        .unwrap();
        {
            let db = init_test_mail_db(&dir);
            db.execute_batch(
                "ALTER TABLE messages ADD COLUMN list_unsubscribe_json TEXT;
                 CREATE TABLE IF NOT EXISTS attachment_bytes (
                    account_id TEXT NOT NULL,
                    email_id TEXT NOT NULL,
                    attachment_id TEXT NOT NULL,
                    filename TEXT,
                    mime TEXT,
                    data BLOB NOT NULL,
                    PRIMARY KEY (account_id, email_id, attachment_id)
                 );
                 CREATE TABLE IF NOT EXISTS blobs (
                    id TEXT PRIMARY KEY,
                    filename TEXT NOT NULL,
                    mime TEXT NOT NULL,
                    data BLOB NOT NULL
                 );",
            )
            .unwrap();
        }

        let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\nINLINE";
        let png_b64 = BASE64_STD.encode(png_bytes);
        let csv_bytes: &[u8] = b"item,qty\napple,2\n";
        let csv_b64 = BASE64_STD.encode(csv_bytes);
        let lazy_pdf: &[u8] = b"%PDF-1.4\nlazy-imap-bytes";
        let lazy_pdf_b64 = BASE64_STD.encode(lazy_pdf);

        let cid_and_att_mime = format!(
            "From: Brand <news@example.com>\r\n\
             To: owner@ex.test\r\n\
             Subject: CID and CSV\r\n\
             References: <ref1@example.com> <ref2@example.com>\r\n\
             List-Unsubscribe: <https://unsub.example.com/u?id=1>, <mailto:leave@example.com?subject=Stop>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"mix1\"\r\n\
             \r\n\
             --mix1\r\n\
             Content-Type: multipart/related; boundary=\"rel1\"\r\n\
             \r\n\
             --rel1\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             \r\n\
             <p>Look</p><img src=\"cid:logo@example.com\">\r\n\
             --rel1\r\n\
             Content-Type: image/png; name=\"logo.png\"\r\n\
             Content-Disposition: inline; filename=\"logo.png\"\r\n\
             Content-Transfer-Encoding: base64\r\n\
             Content-ID: <logo@example.com>\r\n\
             \r\n\
             {png_b64}\r\n\
             --rel1--\r\n\
             --mix1\r\n\
             Content-Type: text/csv; name=\"report.csv\"\r\n\
             Content-Disposition: attachment; filename=\"report.csv\"\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             {csv_b64}\r\n\
             --mix1--\r\n"
        );
        let truncated_hdr =
            "From: Trunc <t@example.com>\r\nSubject: Trunc CID\r\nContent-Type: text/html\r\n\r\n";
        let truncated_body = "<p>Hi</p><img src=\"cid:later@example.com\">";
        let lazy_hdr =
            "From: Docs <d@example.com>\r\nSubject: Lazy\r\nContent-Type: text/plain\r\n\r\n";
        let lazy_bs = "(\"TEXT\" \"PLAIN\" () NIL NIL \"7BIT\" 12 1)(\"APPLICATION\" \"PDF\" (\"NAME\" \"doc.pdf\") NIL NIL \"BASE64\" 64 NIL (\"ATTACHMENT\" (\"FILENAME\" \"doc.pdf\"))) \"MIXED\"";

        let appended_payload = Arc::new(Mutex::new(Vec::<String>::new()));
        let appended_srv = Arc::clone(&appended_payload);

        let imap_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        imap_listener.set_nonblocking(true).unwrap();

        let gmail_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let gmail_port = gmail_listener.local_addr().unwrap().port();
        gmail_listener.set_nonblocking(true).unwrap();

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            db.execute_batch(&format!(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, auth_kind, mail_transport, created_at, gmail_generation)
                 VALUES ('im-w22', 'owner@ex.test', 'owner@ex.test', 'custom', '127.0.0.1', {imap_port}, 0, '127.0.0.1', 587, 0, 'password', 'imap', 100, 1),
                        ('g-w22', 'g@ex.test', 'g@ex.test', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, 'oauth2', 'gmail_api', 100, 1);
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity, provider_id) VALUES
                 ('im-w22', 'INBOX', 'Inbox', 'inbox', 70, NULL),
                 ('im-w22', 'Drafts', 'Drafts', 'drafts', 71, NULL),
                 ('g-w22', 'INBOX', 'Inbox', 'inbox', 1, 'INBOX'),
                 ('g-w22', 'Drafts', 'Drafts', 'drafts', 1, 'DRAFT');
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, is_draft, draft_pending, text_body, html_body)
                 VALUES ('draft-im-1', 'im-w22', 'Drafts', 0, 0, 'td1', '<dim1@ex.test>', 'IMAP Local Draft', 'hi', 'owner@ex.test', '[\"dest@ex.test\"]', '2026-12-09T10:00:00Z', 1000, 1, 1, 'hello', '<p>hello</p>'),
                        ('draft-gm-1', 'g-w22', 'Drafts', 0, 0, '195a0b1c2d3e4f50', '<dgm1@ex.test>', 'Gmail Local Draft', 'hi', 'g@ex.test', '[\"dest@ex.test\"]', '2026-12-09T10:00:00Z', 1000, 1, 1, 'hello gm', '<p>hello gm</p>'),
                        ('m-draft-001122334455667788', 'g-w22', 'Drafts', 0, 0, 'm-draft-001122334455667788', '<dgm2@ex.test>', 'Gmail New Standalone Draft', 'hi', 'g@ex.test', '[\"dest@ex.test\"]', '2026-12-09T10:01:00Z', 1001, 1, 1, 'standalone gm', '<p>standalone gm</p>');"
            )).unwrap();
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_im = Arc::clone(&stop);
        let im_srv = std::thread::spawn(move || {
            while !stop_im.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let mut rdr = std::io::BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tr = line.trim_end_matches(['\r', '\n']);
                    let mut parts = tr.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT") {
                        let uv = if rest.contains("Drafts") { 71 } else { 70 };
                        let _ = s.write_all(
                            format!(
                                "* 3 EXISTS\r\n* OK [UIDVALIDITY {uv}] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID SEARCH") {
                        let _ = s.write_all(
                            format!("* SEARCH 101 102 103\r\n{tag} OK SEARCH\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH") && upper.contains("BODY.PEEK[2]") {
                        let _ = s.write_all(
                            format!("* 1 FETCH (UID 103 BODY[2] {{{}}}\r\n{lazy_pdf_b64})\r\n{tag} OK FETCH\r\n", lazy_pdf_b64.len()).as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH") && upper.contains("BODY.PEEK[]") {
                        let _ = s.write_all(
                            format!("* 1 FETCH (UID 101 FLAGS (\\Seen) RFC822.SIZE {} BODY[] {{{}}}\r\n{cid_and_att_mime})\r\n{tag} OK FETCH\r\n", cid_and_att_mime.len(), cid_and_att_mime.len()).as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH") && upper.contains("BODY.PEEK[HEADER]")
                    {
                        let (h1, b1) = split_raw_rfc822(cid_and_att_mime.as_bytes());
                        let mut resp = format!(
                            "* 1 FETCH (UID 101 FLAGS (\\Seen) INTERNALDATE \"09-Dec-2026 08:00:00 +0000\" RFC822.SIZE {} BODY[HEADER] {{{}}}\r\n",
                            cid_and_att_mime.len(),
                            h1.len(),
                        ).into_bytes();
                        resp.extend_from_slice(h1);
                        resp.extend_from_slice(
                            format!(" BODY[TEXT] {{{}}}\r\n", b1.len()).as_bytes(),
                        );
                        resp.extend_from_slice(b1);
                        resp.extend_from_slice(
                            format!(
                                ")\r\n* 2 FETCH (UID 102 FLAGS (\\Seen) INTERNALDATE \"09-Dec-2026 08:01:00 +0000\" RFC822.SIZE 4096 BODY[HEADER] {{{}}}\r\n{truncated_hdr} BODY[TEXT]<0> {{{}}}\r\n{truncated_body})\r\n* 3 FETCH (UID 103 FLAGS (\\Seen) INTERNALDATE \"09-Dec-2026 08:02:00 +0000\" RFC822.SIZE 128 BODYSTRUCTURE ({lazy_bs}) BODY[HEADER] {{{}}}\r\n{lazy_hdr} BODY[TEXT]<0> 2\r\nhi)\r\n{tag} OK FETCH\r\n",
                                truncated_hdr.len(),
                                truncated_body.len(),
                                lazy_hdr.len(),
                            ).as_bytes(),
                        );
                        let _ = s.write_all(&resp);
                    } else if upper.starts_with("APPEND ") {
                        let lit_start = tr.rfind('{').unwrap();
                        let lit_end = tr.rfind('}').unwrap();
                        let lit_len: usize = tr[lit_start + 1..lit_end].parse().unwrap();
                        let _ = s.write_all(b"+ Ready\r\n");
                        let _ = s.flush();
                        let mut raw_buf = vec![0u8; lit_len];
                        let _ = std::io::Read::read_exact(&mut rdr, &mut raw_buf);
                        let mut crlf = String::new();
                        let _ = rdr.read_line(&mut crlf);
                        appended_srv
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&raw_buf).into_owned());
                        let _ = s.write_all(
                            format!("{tag} OK [APPENDUID 71 555] APPEND ok\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("LIST") {
                        let _ = s.write_all(
                            format!("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren \\Drafts) \"/\" \"Drafts\"\r\n{tag} OK LIST\r\n").as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                    let _ = s.flush();
                }
            }
        });

        let gmail_att: &[u8] = b"gmail-lazy-bytes";
        let gmail_att_b64 = URL_SAFE_NO_PAD.encode(gmail_att);
        let gmail_raw_mime = "From: News <news@example.com>\r\nSubject: Gmail Raw\r\nList-Unsubscribe: <https://unsub.example.com/g>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nHello Gmail\r\n";
        let gmail_raw_b64 = URL_SAFE_NO_PAD.encode(gmail_raw_mime.as_bytes());
        let gmail_draft_calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let gmail_draft_srv = Arc::clone(&gmail_draft_calls);
        let stop_gm = Arc::clone(&stop);
        let gm_srv = std::thread::spawn(move || {
            let mut att_calls = 0usize;
            while !stop_gm.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = gmail_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let (req_line, req_body) = read_http_req_raw(&mut s);
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let (status_line, body) = if req_line.starts_with("POST ")
                    && target.ends_with("/drafts")
                {
                    gmail_draft_srv.lock().unwrap().push(req_body);
                    ("HTTP/1.1 200 OK", json!({ "id": "gdraft-1", "message": { "id": "gm-saved-1", "threadId": "tg1" } }).to_string())
                } else if target.contains("labelIds=INBOX") {
                    (
                        "HTTP/1.1 200 OK",
                        json!({ "messages": [{ "id": "gm-att-msg" }] }).to_string(),
                    )
                } else if target.contains("/messages/gm-att-msg/attachments/GA-1") {
                    att_calls += 1;
                    if att_calls == 1 {
                        (
                            "HTTP/1.1 401 Unauthorized",
                            json!({ "error": "expired" }).to_string(),
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            json!({ "data": gmail_att_b64, "size": gmail_att.len() }).to_string(),
                        )
                    }
                } else if target.contains("/messages/gm-att-msg") && target.contains("format=raw") {
                    (
                        "HTTP/1.1 200 OK",
                        json!({ "id": "gm-att-msg", "raw": gmail_raw_b64 }).to_string(),
                    )
                } else if target.contains("/messages/gm-att-msg") {
                    (
                        "HTTP/1.1 200 OK",
                        json!({
                            "id": "gm-att-msg",
                            "threadId": "tg-a1",
                            "historyId": "99",
                            "labelIds": ["INBOX", "UNREAD"],
                            "snippet": "Gmail att",
                            "payload": {
                                "mimeType": "multipart/mixed",
                                "headers": [
                                    { "name": "Subject", "value": "Gmail Lazy" },
                                    { "name": "From", "value": "News <news@example.com>" },
                                    { "name": "List-Unsubscribe", "value": "<mailto:leave@example.com>" },
                                ],
                                "parts": [
                                    { "partId": "1", "mimeType": "text/plain", "body": { "size": 5 } },
                                    { "partId": "2", "mimeType": "application/octet-stream", "filename": "remote.bin", "body": { "attachmentId": "GA-1", "size": gmail_att.len() } }
                                ]
                            }
                        }).to_string(),
                    )
                } else {
                    ("HTTP/1.1 200 OK", json!({ "messages": [] }).to_string())
                };
                let _ = s.write_all(
                    format!("{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes(),
                );
            }
        });

        let tok_listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tok_port = tok_listener.local_addr().unwrap().port();
        tok_listener.set_nonblocking(true).unwrap();
        let stop_tok = Arc::clone(&stop);
        let tok_srv = std::thread::spawn(move || {
            while !stop_tok.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = tok_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = read_http_req_raw(&mut s);
                let body =
                    json!({ "access_token": "at-refreshed", "expires_in": 3600 }).to_string();
                let _ = s.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes(),
                );
            }
        });

        let mut secrets = HashMap::new();
        secrets.insert(
            "im-w22".to_owned(),
            json!({ "provider": "imap", "password": "pw" }).to_string(),
        );
        secrets.insert(
            "g-w22".to_owned(),
            json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-stale",
                "refreshToken": "rt-w22",
                "expiresAtMs": 9_999_999_999_999_i64,
                "googleClientId": "test-cid.apps.googleusercontent.com",
                "grantedScopes": "https://www.googleapis.com/auth/gmail.modify"
            })
            .to_string(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);
        let cfg = json!({ "imapPort": imap_port, "gmailPort": gmail_port, "tokenPort": tok_port, "nowMs": 1_765_200_050_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));

        let r_im = list_from_network(
            &mut host,
            &json!({ "accountId": "im-w22", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r_im["value"]["success"], true, "{r_im}");
        let r_gm = list_from_network(
            &mut host,
            &json!({ "accountId": "g-w22", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r_gm["value"]["success"], true, "{r_gm}");

        let (gm_msg_id, gm_atts, gm_lu) = {
            let db = open_mail_db(Some(&dir)).unwrap();
            let (html, atts, comp, lu, rh): (Option<String>, String, i64, Option<String>, Option<String>) = db
                .query_row(
                    "SELECT html_body, attachments_json, body_complete, list_unsubscribe_json, recipient_headers_json FROM messages WHERE id = 'im-w22:imap:70:101'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap();
            assert!(
                html.unwrap().contains("data:image/png;base64,"),
                "CID must inline on first sync"
            );
            assert_eq!(comp, 1);
            let atts_v: Value = serde_json::from_str(&atts).unwrap();
            assert_eq!(
                atts_v.as_array().unwrap().len(),
                1,
                "inlined CID must be excluded from attachments: {atts}"
            );
            assert_eq!(atts_v[0]["filename"], "report.csv");
            let lu_v: Value = serde_json::from_str(&lu.unwrap()).unwrap();
            assert_eq!(lu_v["oneClick"], true);
            let rh_v: Value = serde_json::from_str(&rh.unwrap()).unwrap();
            assert_eq!(
                rh_v["references"],
                json!(["<ref1@example.com>", "<ref2@example.com>"])
            );

            let csv_cached: Vec<u8> = db
                .query_row(
                    "SELECT data FROM main.attachment_bytes WHERE account_id = 'im-w22' AND email_id = 'im-w22:imap:70:101'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(csv_cached, csv_bytes);

            let comp_trunc: i64 = db
                .query_row(
                    "SELECT body_complete FROM messages WHERE id = 'im-w22:imap:70:102'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                comp_trunc, 0,
                "unresolved cid: on first sync must force body_complete=0"
            );

            db.query_row(
                "SELECT id, attachments_json, list_unsubscribe_json FROM messages WHERE account_id = 'g-w22' AND gmail_id = 'gm-att-msg'",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
            )
            .unwrap()
        };
        let gm_atts_v: Value = serde_json::from_str(&gm_atts).unwrap();
        assert_eq!(gm_atts_v[0]["providerAttachmentId"], "GA-1");
        assert_eq!(
            serde_json::from_str::<Value>(&gm_lu.unwrap()).unwrap()["urls"][0],
            "mailto:leave@example.com"
        );

        // Lazy on-demand fetch for IMAP BODY.PEEK[2] & Gmail attachments.get (w/ 401 refresh).
        ensure_attachment_bytes_cached(
            &mut host,
            "im-w22",
            "im-w22:imap:70:103",
            Some(&["2".into()]),
        )
        .unwrap();
        ensure_attachment_bytes_cached(&mut host, "g-w22", &gm_msg_id, Some(&["2".into()]))
            .unwrap();
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let im_lazy: Vec<u8> = db.query_row(
                "SELECT data FROM main.attachment_bytes WHERE account_id = 'im-w22' AND email_id = 'im-w22:imap:70:103' AND attachment_id = '2'",
                [],
                |r| r.get(0),
            ).unwrap();
            assert_eq!(im_lazy, lazy_pdf);
            let gm_lazy: Vec<u8> = db.query_row(
                "SELECT data FROM main.attachment_bytes WHERE account_id = 'g-w22' AND email_id = ?1 AND attachment_id = '2'",
                [&gm_msg_id],
                |r| r.get(0),
            ).unwrap();
            assert_eq!(gm_lazy, gmail_att);
        }

        // Raw MIME fetch for unsubscribe + best-effort draft sync (IMAP APPEND + Gmail /drafts).
        let im_raw =
            fetch_raw_message_for_unsubscribe(&mut host, "im-w22", "im-w22:imap:70:101").unwrap();
        assert!(String::from_utf8_lossy(&im_raw)
            .contains("List-Unsubscribe: <https://unsub.example.com/u?id=1>"));
        let gm_raw = fetch_raw_message_for_unsubscribe(&mut host, "g-w22", &gm_msg_id).unwrap();
        assert_eq!(gm_raw, gmail_raw_mime.as_bytes());

        sync_saved_draft_remote(&mut host, "im-w22", "draft-im-1").unwrap();
        sync_saved_draft_remote(&mut host, "g-w22", "draft-gm-1").unwrap();
        sync_saved_draft_remote(&mut host, "g-w22", "m-draft-001122334455667788").unwrap();
        assert!(!appended_payload.lock().unwrap().is_empty());
        {
            let calls = gmail_draft_calls.lock().unwrap();
            assert_eq!(calls.len(), 2, "{calls:?}");
            let reply_req: Value = serde_json::from_str(&calls[0]).unwrap();
            assert_eq!(reply_req["message"]["threadId"], "195a0b1c2d3e4f50");
            let standalone_req: Value = serde_json::from_str(&calls[1]).unwrap();
            assert!(
                standalone_req["message"].get("threadId").is_none(),
                "new standalone m-draft-* must omit threadId: {standalone_req}"
            );
        }
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let (im_pend, im_uid, im_uv): (i64, i64, i64) = db
                .query_row(
                    "SELECT draft_pending, uid, uid_validity FROM messages WHERE id = 'draft-im-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((im_pend, im_uid, im_uv), (0, 555, 71));
            for id in ["draft-gm-1", "m-draft-001122334455667788"] {
                let (gm_pend, gm_gid): (i64, Option<String>) = db
                    .query_row(
                        "SELECT draft_pending, gmail_id FROM messages WHERE id = ?1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(gm_pend, 0);
                assert_eq!(gm_gid.as_deref(), Some("gm-saved-1"));
            }
        }

        stop.store(true, Ordering::SeqCst);
        im_srv.join().unwrap();
        gm_srv.join().unwrap();
        tok_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w2_2_imap_fetched_full_with_dangling_cid_keeps_body_complete_and_attachments() {
        let csv_bytes = b"col,val\nok,1\n";
        let csv_b64 = BASE64_STD.encode(csv_bytes);
        let raw_mime = format!(
            "From: Sender <s@example.com>\r\n\
             Subject: Dangling CID Full Fetch\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"mix-cid\"\r\n\
             \r\n\
             --mix-cid\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             \r\n\
             <p>Hello</p><img src=\"cid:missing@example.com\">\r\n\
             --mix-cid\r\n\
             Content-Type: text/csv; name=\"report.csv\"\r\n\
             Content-Disposition: attachment; filename=\"report.csv\"\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             {csv_b64}\r\n\
             --mix-cid--\r\n"
        );
        let make_raw = |fetched_full: bool| ImapFetchedRaw {
            uid: 201,
            flags: vec!["\\Seen".to_owned()],
            internal_date_ms: Some(1_765_200_050_000),
            rfc822_size: raw_mime.len(),
            bodystructure: None,
            header_bytes: Vec::new(),
            body_bytes: Vec::new(),
            full_bytes: raw_mime.as_bytes().to_vec(),
            fetched_full,
            sections: HashMap::new(),
        };

        let partial = convert_imap_fetched_row("im-cid", "INBOX", 10, 0, make_raw(false));
        assert!(
            !partial.body_complete,
            "partial fetch with unresolved cid: must remain incomplete"
        );
        assert!(partial.decoded_attachments.is_empty());

        let full = convert_imap_fetched_row("im-cid", "INBOX", 10, 0, make_raw(true));
        assert!(
            full.body_complete,
            "full fetch with dangling cid: must be body_complete=true"
        );
        assert_eq!(full.decoded_attachments.len(), 1);
        assert_eq!(full.decoded_attachments[0].filename, "report.csv");
        assert_eq!(full.decoded_attachments[0].data, csv_bytes);
    }

    #[test]
    fn w1b_parse_tz_offset_secs_handles_non_ascii_without_panic() {
        assert_eq!(parse_tz_offset_secs("+1\u{e9}0"), 0);
        assert_eq!(parse_tz_offset_secs("+1\u{80}0"), 0);
        assert_eq!(parse_tz_offset_secs("+12\u{e9}0"), 0);
        assert_eq!(parse_tz_offset_secs("+0800"), 8 * 3600);
        assert_eq!(parse_tz_offset_secs("+08:30"), 8 * 3600 + 30 * 60);
    }

    #[test]
    fn w1b_read_smtp_reply_lines_handles_non_ascii_without_panic() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut bad1 = tokio::io::BufReader::new("é€\r\n".as_bytes());
            assert_eq!(read_smtp_reply_lines_async(&mut bad1).await, None);
            let mut bad2 = tokio::io::BufReader::new("250é\r\n".as_bytes());
            assert_eq!(read_smtp_reply_lines_async(&mut bad2).await, None);
            let mut ok = tokio::io::BufReader::new("250-Hello\r\n250 OK\r\n".as_bytes());
            assert_eq!(
                read_smtp_reply_lines_async(&mut ok).await,
                Some((250, vec!["Hello".to_owned(), "OK".to_owned()]))
            );
        });
    }

    #[test]
    fn w1b_imap_case_insensitive_search_and_tagged_ok() {
        assert_eq!(
            parse_imap_search_uids(&["* search 10 20".to_owned()]),
            vec![10, 20]
        );
        assert_eq!(
            parse_imap_search_uids(&["* Search 30".to_owned()]),
            vec![30]
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut r1 =
                tokio::io::BufReader::new("A002 ok [READ-WRITE] SELECT completed\r\n".as_bytes());
            let (ok1, _, _) =
                read_imap_tagged_bounded_timeout(&mut r1, "A002", Duration::from_secs(2))
                    .await
                    .unwrap();
            assert!(ok1, "lowercase ok must be accepted");

            let mut r2 = tokio::io::BufReader::new("A002 OKAY\r\n".as_bytes());
            let (ok2, _, _) =
                read_imap_tagged_bounded_timeout(&mut r2, "A002", Duration::from_secs(2))
                    .await
                    .unwrap();
            assert!(!ok2, "OKAY is not IMAP OK");
        });
    }

    #[test]
    fn w1b_imap_lowercase_exists_search_and_missing_exists_preserve_cache() {
        use std::io::{BufRead, BufReader as StdBufReader, Write};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w1b-imap-sync-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let db = init_test_mail_db(&dir);
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, auth_kind, mail_transport, gmail_generation)
                 VALUES ('im-w1b','u@imap.example','u@imap.example','custom','127.0.0.1',143,0,'',0,0,'/',NULL,1000,'IMAP','password','imap',0);
                 INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total, synced_at)
                 VALUES ('im-w1b','INBOX','INBOX','inbox',NULL,88,0,2,1000);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts)
                 VALUES ('im-w1b:imap:88:10','im-w1b','INBOX',10,88,'t10','Msg 10','2026-12-08T10:00:00.000Z',1000),
                        ('im-w1b:imap:88:11','im-w1b','INBOX',11,88,'t11','Msg 11','2026-12-08T10:01:00.000Z',1001);",
            )
            .unwrap();
        }

        // mode 0 = missing EXISTS in SELECT (must error and preserve 2 cached msgs)
        // mode 1 = lowercase "* 2 exists", "* search 10 11", and "{tag} ok" (must succeed and preserve 2 cached msgs)
        let mode = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mode_srv = Arc::clone(&mode);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let imap_port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let greet_kw = if mode_srv.load(Ordering::SeqCst) == 0 {
                    "OK"
                } else {
                    "ok"
                };
                let _ = s.write_all(format!("* {greet_kw} imap-w1b\r\n").as_bytes());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let ok_kw = if mode_srv.load(Ordering::SeqCst) == 0 {
                            "OK"
                        } else {
                            "ok"
                        };
                        let _ = s.write_all(format!("{tag} {ok_kw} LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        if mode_srv.load(Ordering::SeqCst) == 0 {
                            let _ = s.write_all(
                                format!(
                                    "* OK [UIDVALIDITY 88] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n"
                                )
                                .as_bytes(),
                            );
                        } else {
                            let _ = s.write_all(
                                format!("* 2 exists\r\n* ok [uidvalidity 88] ok\r\n{tag} ok [read-write] SELECT\r\n")
                                    .as_bytes(),
                            );
                        }
                    } else if upper == "UID SEARCH ALL" {
                        let _ = s.write_all(
                            format!("* search 10 11\r\n{tag} ok UID SEARCH\r\n").as_bytes(),
                        );
                    } else if let Some(after) = upper.strip_prefix("UID FETCH ") {
                        let req_spec = after.split_whitespace().next().unwrap_or("");
                        let req_uids: Vec<i64> = req_spec
                            .split(',')
                            .filter_map(|p| p.parse::<i64>().ok())
                            .collect();
                        for (idx, &uid) in req_uids.iter().enumerate() {
                            let hdr = format!("From: A <a@example>\r\nSubject: Msg {uid}\r\nMessage-ID: <m{uid}@ex>\r\nDate: Tue, 08 Dec 2026 10:00:00 -0500\r\n\r\n");
                            let _ = s.write_all(
                                format!(
                                    "* {} FETCH (UID {uid} FLAGS () RFC822.SIZE 100 BODY[HEADER] {{{}}}\r\n{hdr} BODY[TEXT]<0> {{2}}\r\nhi)\r\n",
                                    idx + 1,
                                    hdr.len()
                                )
                                .as_bytes(),
                            );
                        }
                        let _ = s.write_all(format!("{tag} ok UID FETCH\r\n").as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let cfg = json!({ "imapPort": imap_port, "nowMs": 1_765_200_000_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert("im-w1b".to_owned(), "pw".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // Phase 1: SELECT omitting EXISTS must fail sync (sync.state == "error") and preserve cache.
        let r1 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-w1b", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(
            r1["value"]["data"]["sync"]["state"], "error",
            "missing EXISTS in SELECT must return sync error instead of treating folder as empty: {r1}"
        );
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let cnt: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = 'im-w1b' AND folder_path = 'INBOX'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cnt, 2, "missing EXISTS must not wipe local cached messages");
        }

        // Phase 2: lowercase `* 2 exists`, `* search 10 11`, and `{tag} ok` must succeed and retain both messages.
        mode.store(1, Ordering::SeqCst);
        let r2 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-w1b", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(
            r2["value"]["data"]["sync"]["state"], "done",
            "lowercase IMAP responses should sync cleanly: {r2}"
        );
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let cnt: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = 'im-w1b' AND folder_path = 'INBOX'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                cnt, 2,
                "lowercase EXISTS/SEARCH must not wipe cached messages"
            );
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w2a_verify_reconciled_unknown_remove_and_imap_gmail_migration_unblocked() {
        use std::io::{BufRead as _, Write as _};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w2a-mig-reconcile-{nanos}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"sec"}}"#,
        )
        .unwrap();

        {
            let db = init_test_mail_db(&dir);
            db.execute_batch(
                "CREATE TABLE mail_actions (
                    id TEXT PRIMARY KEY,
                    batch_id TEXT NOT NULL,
                    message_id TEXT NOT NULL,
                    account_id TEXT NOT NULL,
                    generation INTEGER NOT NULL,
                    intent_json TEXT NOT NULL,
                    prior_json TEXT NOT NULL,
                    prior_row_json TEXT,
                    source_json TEXT NOT NULL,
                    phase TEXT NOT NULL,
                    receipt TEXT,
                    error TEXT,
                    undo_op_id TEXT,
                    created_at INTEGER NOT NULL
                 );
                 CREATE TABLE gmail_messages (
                    account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT
                 );
                 INSERT INTO accounts (
                    id, email, username, profile, imap_host, imap_port, imap_tls,
                    smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at,
                    display_name, label, auth_kind, mail_transport, gmail_generation
                 ) VALUES (
                    'acct-mig-rec', 'mig@gmail.com', 'mig@gmail.com', 'gmail', '127.0.0.1', 993, 0,
                    '127.0.0.1', 465, 0, '/', NULL, 1000, 'Mig', NULL, 'oauth2', 'imap', 0
                 );
                 ALTER TABLE folders ADD COLUMN uid_cursor INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE folders ADD COLUMN initial_sync_done INTEGER NOT NULL DEFAULT 1;
                 INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, uid_cursor, synced_at, initial_sync_done)
                 VALUES ('acct-mig-rec', 'INBOX', 'Inbox', 'inbox', '', 1, 42, 1000, 1);
                 INSERT INTO messages (
                    id, account_id, folder_path, uid, uid_validity, thread_id, subject,
                    from_addr, date_iso, list_sort_ts, unread, starred, is_draft
                 ) VALUES (
                    'acct-mig-rec:imap:1:42', 'acct-mig-rec', 'INBOX', 42, 1, 't-42', 'Stay',
                    's@example.test', '2026-12-10T00:00:00Z', 100, 1, 0, 0
                 );
                 INSERT INTO mail_actions (
                    id, batch_id, message_id, account_id, generation, intent_json, prior_json,
                    prior_row_json, source_json, phase, receipt, error, undo_op_id, created_at
                 ) VALUES (
                    'act-unk-move', 'b1', 'acct-mig-rec:imap:1:42', 'acct-mig-rec', 1,
                    '{\"kind\":\"remove\",\"permanent\":false,\"destPath\":\"Trash\"}',
                    '{\"folderPath\":\"INBOX\",\"uid\":42,\"uidValidity\":1}',
                    NULL,
                    '{\"folderPath\":\"INBOX\",\"uid\":42,\"uidValidity\":1,\"confirmed\":true}',
                    'closed', 'unknown', 'Disconnected after UID MOVE', NULL, 1
                 ), (
                    'act-sup-undo', 'b2', 'acct-mig-rec:imap:1:42', 'acct-mig-rec', 2,
                    '{\"kind\":\"undo\",\"restore\":{\"folderPath\":\"INBOX\",\"uid\":42,\"uidValidity\":1}}',
                    '{\"folderPath\":\"INBOX\",\"uid\":42,\"uidValidity\":1}',
                    NULL,
                    '{\"folderPath\":\"INBOX\",\"uid\":42,\"uidValidity\":1,\"confirmed\":true}',
                    'closed', 'superseded', NULL, NULL, 2
                 );",
            )
            .unwrap();
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_imap = Arc::clone(&stop);
        let imap_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 AUTH=XOAUTH2] ready\r\n");
                let mut rdr = std::io::BufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tr = line.trim().to_owned();
                    let mut parts = tr.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A001");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("AUTHENTICATE") || upper.starts_with("LOGIN") {
                        let _ = s.write_all(format!("{tag} OK auth\r\n").as_bytes());
                    } else if upper.starts_with("SELECT") {
                        let _ = s.write_all(
                            format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("UID SEARCH") {
                        let _ = s.write_all(format!("* SEARCH\r\n{tag} OK SEARCH\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH 42 (UID FLAGS)") {
                        let _ = s.write_all(
                            format!("* 1 FETCH (UID 42 FLAGS ())\r\n{tag} OK UID FETCH\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("LIST") {
                        let _ = s.write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let stop_http = Arc::clone(&stop);
        let http_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        http_listener.set_nonblocking(true).unwrap();
        let http_srv = std::thread::spawn(move || {
            while !stop_http.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = http_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let (head, _) = read_http_req_raw(&mut tcp);
                if head.starts_with("POST /token") {
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"access_token":"at-mig","refresh_token":"rt-mig","expires_in":3600,"token_type":"Bearer","scope":"openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic"}"#,
                    );
                } else if head.contains("/userinfo") {
                    write_http_json_raw(&mut tcp, 200, r#"{"email":"mig@gmail.com","name":"Mig"}"#);
                } else if head.contains("/profile") {
                    write_http_json_raw(&mut tcp, 200, r#"{"emailAddress":"mig@gmail.com"}"#);
                } else {
                    write_http_json_raw(&mut tcp, 200, "{}");
                }
            }
        });

        let cfg = json!({
            "imapPort": imap_port,
            "tokenPort": http_port,
            "apiPort": http_port,
            "gmailPort": http_port,
            "authCode": "code-mig",
            "nowMs": 200_000
        })
        .to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert(
            "acct-mig-rec".to_owned(),
            serde_json::to_string(&StoredGrantBlob {
                provider: "google".to_owned(),
                purpose: "imap".to_owned(),
                refresh_token: "rt-old".to_owned(),
                access_token: "at-old".to_owned(),
                expires_at: 9_999_999_999,
                expires_at_ms: 9_999_999_999_000,
                granted_scopes: "openid email https://mail.google.com/".to_owned(),
                requested_scopes: "openid email https://mail.google.com/".to_owned(),
                google_client_id: Some("123.apps.googleusercontent.com".to_owned()),
            })
            .unwrap(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // Before folder reconciliation, unresolved unknown/superseded moves still block migration.
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            assert_eq!(gmail_migration_blockers(&db, "acct-mig-rec"), 2);
        }

        // Refresh INBOX -> server confirms UID 42 is still in INBOX (warm reconciliation).
        let sync_res = list_from_network(
            &mut host,
            &json!({ "accountId": "acct-mig-rec", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(
            sync_res["value"]["data"]["sync"]["state"], "done",
            "{sync_res}"
        );

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            assert_eq!(
                gmail_migration_blockers(&db, "acct-mig-rec"),
                0,
                "folder reconciliation confirming UID 42 must clear stale unknown/superseded move blockers"
            );
        }

        let mig = migrate_gmail(
            &mut host,
            &json!({ "accountId": "acct-mig-rec", "confirmed": true }),
        );
        assert_eq!(
            mig["value"]["success"], true,
            "migrate_gmail must succeed once stale unknown/superseded moves were reconciled: {mig}"
        );

        stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        http_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w2a_gmail_history_sync_probes_unreconciled_unknown_action_and_clears_blocker() {
        use std::sync::atomic::AtomicUsize;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w2a-gmail-hist-probe-{nanos}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"sec"}}"#,
        )
        .unwrap();

        {
            let db = init_test_mail_db(&dir);
            db.execute_batch(
                "CREATE TABLE gmail_messages (
                    account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT
                 );
                 CREATE TABLE mail_actions (
                    id TEXT PRIMARY KEY,
                    batch_id TEXT NOT NULL,
                    message_id TEXT NOT NULL,
                    account_id TEXT NOT NULL,
                    generation INTEGER NOT NULL,
                    intent_json TEXT NOT NULL,
                    prior_json TEXT NOT NULL,
                    prior_row_json TEXT,
                    source_json TEXT NOT NULL,
                    phase TEXT NOT NULL,
                    receipt TEXT,
                    error TEXT,
                    undo_op_id TEXT,
                    created_at INTEGER NOT NULL
                 );
                 INSERT INTO accounts (
                    id, email, username, profile, imap_host, imap_port, imap_tls,
                    smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at,
                    display_name, label, auth_kind, mail_transport, gmail_generation
                 ) VALUES (
                    'g-hist', 'hist@gmail.com', 'hist@gmail.com', 'gmail', 'imap.gmail.com', 993, 1,
                    'smtp.gmail.com', 465, 1, '/', NULL, 1000, 'Hist', NULL, 'oauth2', 'gmail_api', 1
                 );
                 INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, synced_at)
                 VALUES ('g-hist', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1000);
                 INSERT INTO messages (
                    id, account_id, folder_path, uid, uid_validity, thread_id, subject,
                    from_addr, date_iso, list_sort_ts, unread, starred, is_draft, gmail_id
                 ) VALUES (
                    'g-hist:gm-9', 'g-hist', 'INBOX', 9, 1, 'tg9', 'Moved On Server',
                    's@example.test', '2026-12-10T00:00:00Z', 100, 1, 0, 0, 'gm-9'
                 );
                 INSERT INTO gmail_messages VALUES ('g-hist', 'gm-9', 1, '[\"INBOX\"]');
                 INSERT INTO mail_actions VALUES (
                    'act-g-unk', 'b1', 'g-hist:gm-9', 'g-hist', 1,
                    '{\"kind\":\"remove\",\"destPath\":\"Trash\"}',
                    '{\"folderPath\":\"INBOX\",\"uid\":9,\"uidValidity\":1}',
                    NULL,
                    '{\"folderPath\":\"INBOX\",\"uid\":9,\"uidValidity\":1,\"gmailId\":\"gm-9\",\"confirmed\":true}',
                    'closed', 'unknown', 'HTTP 500', NULL, 1
                 );",
            )
            .unwrap();
            save_gmail_folder_sync_state(
                &db,
                "g-hist",
                "INBOX",
                &crate::storage::GmailFolderSyncState {
                    history_id: "500".into(),
                    page_token: String::new(),
                    initial_sync_done: true,
                    horizon_days: None,
                    has_stored_horizon: true,
                },
                1000,
            );
        }

        let probe_hits = Arc::new(AtomicUsize::new(0));
        let probe_hits_srv = Arc::clone(&probe_hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let (head, _) = read_http_req_raw(&mut tcp);
                if head.contains("/history") {
                    write_http_json_raw(&mut tcp, 200, r#"{"historyId":"501","history":[]}"#);
                } else if head.contains("/messages/gm-9") {
                    probe_hits_srv.fetch_add(1, Ordering::SeqCst);
                    write_http_json_raw(
                        &mut tcp,
                        200,
                        r#"{"id":"gm-9","threadId":"tg9","labelIds":["TRASH"],"internalDate":"1765200000000","payload":{"headers":[{"name":"Subject","value":"Moved On Server"},{"name":"From","value":"s@example.test"},{"name":"Date","value":"Tue, 08 Dec 2026 10:00:00 +0000"}]}}"#,
                    );
                } else {
                    write_http_json_raw(&mut tcp, 200, "{}");
                }
            }
        });

        let cfg = json!({
            "tokenPort": port,
            "apiPort": port,
            "gmailPort": port,
            "nowMs": 300_000
        })
        .to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert(
            "g-hist".to_owned(),
            serde_json::to_string(&StoredGrantBlob {
                provider: "google".to_owned(),
                purpose: "imap".to_owned(),
                refresh_token: "rt-h".to_owned(),
                access_token: "at-h".to_owned(),
                expires_at: 9_999_999_999,
                expires_at_ms: 9_999_999_999_000,
                granted_scopes: "openid email https://www.googleapis.com/auth/gmail.modify"
                    .to_owned(),
                requested_scopes: "openid email https://www.googleapis.com/auth/gmail.modify"
                    .to_owned(),
                google_client_id: Some("123.apps.googleusercontent.com".to_owned()),
            })
            .unwrap(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            assert_eq!(gmail_migration_blockers(&db, "g-hist"), 1);
        }

        let res = list_from_network(
            &mut host,
            &json!({ "accountId": "g-hist", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(res["value"]["data"]["sync"]["state"], "done", "{res}");
        assert_eq!(probe_hits.load(Ordering::SeqCst), 1);

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            assert_eq!(gmail_migration_blockers(&db, "g-hist"), 0);
            let in_inbox: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE id = 'g-hist:gm-9' AND folder_path = 'INBOX'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                in_inbox, 0,
                "probed TRASH label must prune stale INBOX copy"
            );
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_p2_verify_gmail_non_inbox_list_unsubscribe_row_id() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT,
                imap_host TEXT, imap_port INTEGER, imap_tls INTEGER,
                smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER,
                delimiter TEXT, auth_error TEXT, created_at INTEGER,
                display_name TEXT, label TEXT, auth_kind TEXT,
                mail_transport TEXT, gmail_generation INTEGER
             );
             CREATE TABLE folders (
                account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                well_known TEXT, provider_id TEXT, unread INTEGER DEFAULT 0,
                total INTEGER DEFAULT 0, synced_at INTEGER,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
                subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
                to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                bcc_json TEXT NOT NULL DEFAULT '[]', recipient_headers_json TEXT,
                date_iso TEXT NOT NULL DEFAULT '', list_sort_ts INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
                has_attachments INTEGER NOT NULL DEFAULT 0, attachments_json TEXT NOT NULL DEFAULT '[]',
                html_body TEXT, text_body TEXT, body_complete INTEGER NOT NULL DEFAULT 0,
                has_body INTEGER NOT NULL DEFAULT 0, gmail_id TEXT, list_unsubscribe_json TEXT
             );
             INSERT INTO accounts (id, email, username, profile, auth_kind, mail_transport, created_at, gmail_generation)
             VALUES ('g-unsub', 'u@gmail.com', 'u@gmail.com', 'gmail', 'oauth2', 'gmail_api', 1000, 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id)
             VALUES ('g-unsub', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                    ('g-unsub', 'Archive', 'Archive', 'archive', 'ARCHIVE');",
        )
        .unwrap();

        let account = crate::storage::account_by_id(&db, "g-unsub").unwrap();
        let overrides = TestLoopbackEndpoints::default();

        let inbox_detail = json!({
            "id": "gm-shared",
            "threadId": "tg-shared",
            "labelIds": ["INBOX"],
            "internalDate": "1765200001000",
            "snippet": "inbox copy",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "Subject", "value": "Newsletter" },
                    { "name": "From", "value": "News <news@example.com>" },
                    { "name": "List-Unsubscribe", "value": "<https://inbox.example.com/unsub>" },
                    { "name": "List-Unsubscribe-Post", "value": "List-Unsubscribe=One-Click" }
                ]
            }
        });
        let inbox_listed: HashSet<String> = ["gm-shared".to_owned()].into_iter().collect();
        persist_gmail_details_batch(
            &mut db,
            &account,
            "INBOX",
            "INBOX",
            false,
            true,
            &inbox_listed,
            Vec::new(),
            vec![("gm-shared".to_owned(), inbox_detail)],
            &overrides,
        )
        .unwrap();

        let archive_shared_detail = json!({
            "id": "gm-shared",
            "threadId": "tg-shared",
            "labelIds": ["ARCHIVE"],
            "internalDate": "1765200001000",
            "snippet": "archive copy",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "Subject", "value": "Newsletter" },
                    { "name": "From", "value": "News <news@example.com>" },
                    { "name": "List-Unsubscribe", "value": "<https://archive.example.com/shared>" }
                ]
            }
        });
        let archive_only_detail = json!({
            "id": "gm-arch-only",
            "threadId": "tg-arch",
            "labelIds": ["ARCHIVE"],
            "internalDate": "1765200002000",
            "snippet": "archive only",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    { "name": "Subject", "value": "Archive Only" },
                    { "name": "From", "value": "List <list@example.com>" },
                    { "name": "List-Unsubscribe", "value": "<https://archive.example.com/only>" }
                ]
            }
        });
        let archive_listed: HashSet<String> = ["gm-shared".to_owned(), "gm-arch-only".to_owned()]
            .into_iter()
            .collect();
        persist_gmail_details_batch(
            &mut db,
            &account,
            "Archive",
            "ARCHIVE",
            false,
            true,
            &archive_listed,
            Vec::new(),
            vec![
                ("gm-shared".to_owned(), archive_shared_detail),
                ("gm-arch-only".to_owned(), archive_only_detail),
            ],
            &overrides,
        )
        .unwrap();

        let inbox_lu: Option<String> = db
            .query_row(
                "SELECT list_unsubscribe_json FROM messages WHERE id = 'g-unsub:gm-shared'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let archive_shared_lu: Option<String> = db
            .query_row(
                "SELECT list_unsubscribe_json FROM messages WHERE id = 'g-unsub:Archive:gm-shared'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let archive_only_lu: Option<String> = db
            .query_row(
                "SELECT list_unsubscribe_json FROM messages WHERE id = 'g-unsub:Archive:gm-arch-only'",
                [],
                |r| r.get(0),
            )
            .unwrap();

        assert!(
            archive_only_lu
                .as_deref()
                .is_some_and(|s| s.contains("https://archive.example.com/only")),
            "non-INBOX row must receive list_unsubscribe_json, got {archive_only_lu:?}"
        );
        assert!(
            archive_shared_lu
                .as_deref()
                .is_some_and(|s| s.contains("https://archive.example.com/shared")),
            "non-INBOX shared row must receive list_unsubscribe_json, got {archive_shared_lu:?}"
        );
        assert!(
            inbox_lu
                .as_deref()
                .is_some_and(|s| s.contains("https://inbox.example.com/unsub")),
            "INBOX row must not be overwritten by Archive sync, got {inbox_lu:?}"
        );
    }

    #[test]
    fn w3_p2_verify_imap_mime_boundary_line_start_and_tail() {
        let raw_mime = concat!(
            "preamble --bnd\r\n",
            "--bnd \t\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "Intro with inline --bnd mid-line\r\n",
            "  --bnd\r\n",
            "--bnd--foo on line start\r\n",
            "--bnd_extra also not a boundary\r\n",
            "Final line\r\n",
            "--bnd\t \r\n",
            "Content-Type: multipart/alternative; boundary=\"bnd_alt\"\r\n",
            "\r\n",
            "--bnd_alt\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>Nested HTML</p>\r\n",
            "--bnd_alt--\r\n",
            "--bnd\n",
            "Content-Type: application/pdf; name=\"doc.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"doc.pdf\"\r\n",
            "\r\n",
            "PDFDATA\r\n",
            "--bnd--  \r\n",
            "epilogue\r\n"
        );
        let hdrs = vec![(
            "content-type".to_owned(),
            "multipart/mixed; boundary=\"bnd\"".to_owned(),
        )];
        let parsed =
            extract_imap_mime_parts_with_cid(&hdrs, raw_mime.as_bytes(), 1024 * 1024, false);
        assert!(
            !parsed.unclosed_multipart,
            "valid closing boundary with LWSP+CRLF must close"
        );
        assert!(
            parsed.text_body.contains("inline --bnd mid-line")
                && parsed.text_body.contains("  --bnd")
                && parsed.text_body.contains("--bnd--foo on line start")
                && parsed.text_body.contains("--bnd_extra also not a boundary")
                && parsed.text_body.contains("Final line"),
            "text_body truncated or mis-split: {:?}",
            parsed.text_body
        );
        assert_eq!(parsed.html_body.as_deref(), Some("<p>Nested HTML</p>"));
        assert_eq!(
            parsed.attachments.len(),
            1,
            "attachment dropped: {:?}",
            parsed.attachments
        );
        assert_eq!(parsed.attachments[0]["filename"], "doc.pdf");

        // Closing delimiter at EOF without trailing newline and with LWSP must also close cleanly.
        let eof_close_mime = concat!(
            "--bnd\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "EOF body\r\n",
            "--bnd-- \t"
        );
        let parsed_eof =
            extract_imap_mime_parts_with_cid(&hdrs, eof_close_mime.as_bytes(), 1024 * 1024, false);
        assert!(
            !parsed_eof.unclosed_multipart,
            "closing boundary at EOF with LWSP must close"
        );
        assert_eq!(parsed_eof.text_body.trim(), "EOF body");

        // Only a bogus --bnd--foo line and no valid closing delimiter leaves unclosed_multipart=true.
        let bogus_close_mime = concat!(
            "--bnd\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "--bnd--foo\r\n",
            "after bogus\r\n"
        );
        let parsed_unclosed = extract_imap_mime_parts_with_cid(
            &hdrs,
            bogus_close_mime.as_bytes(),
            1024 * 1024,
            false,
        );
        assert!(
            parsed_unclosed.unclosed_multipart,
            "bogus closing suffix must not mark closed"
        );
        assert!(parsed_unclosed.text_body.contains("after bogus"));
    }

    #[test]
    fn r3_w2a_imap_uidvalidity_empty_mailbox_resets_uid_cursor_and_syncs_uid_1() {
        use std::io::{BufRead, BufReader as StdBufReader, Write};
        let dir = std::env::temp_dir().join(format!("morrow-r3w2a-uv0-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let mut db = init_test_mail_db(&dir);
            ensure_folder_sync_columns(&db);
            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "im-uv0",
                    email: "u@imap.example",
                    username: "u@imap.example",
                    profile: "custom",
                    imap_host: "127.0.0.1",
                    imap_port: 143,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "password",
                    mail_transport: "imap",
                    display_name: Some("IMAP"),
                    created_at: 1000,
                },
                Some(&[(
                    "INBOX".to_owned(),
                    "INBOX".to_owned(),
                    Some("inbox".to_owned()),
                    None,
                )]),
                false,
            )
            .unwrap();
            db.execute(
                "UPDATE folders SET uid_validity = 88, uid_cursor = 500, synced_at = 1000, initial_sync_done = 1
                 WHERE account_id = 'im-uv0' AND path = 'INBOX'",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread)
                 VALUES ('im-uv0:imap:88:500', 'im-uv0', 'INBOX', 500, 88, 't500', 'Old Epoch', 'old', 'a@ex', '2026-12-08T10:00:00Z', 1000, 1)",
                [],
            )
            .unwrap();
        }

        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let phase_srv = Arc::clone(&phase);
        let cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let cmds_srv = Arc::clone(&cmds);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK imap-uv0\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    cmds_srv.lock().unwrap().push(cmd.to_owned());
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    let cur_phase = phase_srv.load(Ordering::SeqCst);
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let exists = if cur_phase == 0 { 0 } else { 1 };
                        let _ = s.write_all(
                            format!("* {exists} EXISTS\r\n* OK [UIDVALIDITY 89] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper == "UID SEARCH ALL" {
                        let search = if cur_phase == 0 {
                            "* SEARCH\r\n"
                        } else {
                            "* SEARCH 1\r\n"
                        };
                        let _ = s.write_all(format!("{search}{tag} OK UID SEARCH\r\n").as_bytes());
                    } else if let Some(after) = upper.strip_prefix("UID SEARCH UID ") {
                        let start = after
                            .split(':')
                            .next()
                            .and_then(|n| n.trim().parse::<i64>().ok())
                            .unwrap_or(1);
                        let search = if cur_phase > 0 && start <= 1 {
                            "* SEARCH 1\r\n"
                        } else {
                            "* SEARCH\r\n"
                        };
                        let _ = s.write_all(format!("{search}{tag} OK UID SEARCH\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH ") {
                        let flags_only = upper.contains("(UID FLAGS)");
                        if flags_only {
                            let _ = s.write_all(b"* 1 FETCH (UID 1 FLAGS ())\r\n");
                        } else {
                            let hdr = "From: New <new@example>\r\nSubject: Epoch 89 Msg 1\r\nMessage-ID: <m1-89@ex>\r\nDate: Wed, 09 Dec 2026 10:00:00 +0000\r\n\r\n";
                            let _ = s.write_all(
                                format!(
                                    "* 1 FETCH (UID 1 FLAGS () RFC822.SIZE 120 BODYSTRUCTURE (\"text\" \"plain\" (\"charset\" \"utf-8\") NIL NIL \"7bit\" 9 1) BODY[HEADER] {{{}}}\r\n{hdr} BODY[TEXT]<0> {{9}}\r\nNew epoch)\r\n",
                                    hdr.len()
                                )
                                .as_bytes(),
                            );
                        }
                        let _ = s.write_all(format!("{tag} OK UID FETCH\r\n").as_bytes());
                    } else if upper.starts_with("LIST ") {
                        let _ = s.write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let cfg = json!({ "imapPort": port, "nowMs": 1_765_200_000_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert("im-uv0".to_owned(), "pw".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // Phase 0: UIDVALIDITY rotates 88 -> 89 while INBOX is empty (0 EXISTS).
        let r0 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-uv0", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r0["value"]["success"], true, "{r0}");
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let (uv, cursor): (i64, i64) = db
                .query_row(
                    "SELECT uid_validity, uid_cursor FROM folders WHERE account_id = 'im-uv0' AND path = 'INBOX'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(uv, 89);
            assert_eq!(
                cursor, 0,
                "UIDVALIDITY rotation on empty mailbox must unconditionally reset uid_cursor to 0"
            );
            let old_cnt: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = 'im-uv0'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old_cnt, 0);
        }

        // Phase 1: New message UID 1 arrives under epoch 89 and must be synced.
        phase.store(1, Ordering::SeqCst);
        cmds.lock().unwrap().clear();
        let r1 = list_from_network(
            &mut host,
            &json!({ "accountId": "im-uv0", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r1["value"]["success"], true, "{r1}");
        {
            let guard = cmds.lock().unwrap();
            assert!(
                !guard.iter().any(|c| c.contains("UID SEARCH UID 501:")),
                "must not search from stale pre-rotation cursor 501: {guard:?}"
            );
            let db = open_mail_db(Some(&dir)).unwrap();
            let (cnt, uid, uv, subj): (i64, i64, i64, String) = db
                .query_row(
                    "SELECT COUNT(*), MAX(uid), MAX(uid_validity), MAX(subject) FROM messages WHERE account_id = 'im-uv0'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(cnt, 1, "new epoch UID 1 must be synced");
            assert_eq!((uid, uv, subj.as_str()), (1, 89, "Epoch 89 Msg 1"));
            let cursor_after: i64 = db
                .query_row(
                    "SELECT uid_cursor FROM folders WHERE account_id = 'im-uv0' AND path = 'INBOX'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cursor_after, 1);
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r3_w2a_imap_on_sync_rules_uidvalidity_reset_and_missing_copyuid() {
        use std::io::{BufRead, BufReader as StdBufReader, Write};
        let dir = std::env::temp_dir().join(format!("morrow-r3w2a-rules-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let mut db = init_test_mail_db(&dir);
            ensure_folder_sync_columns(&db);
            db.execute_batch(
                "CREATE TABLE inbox_rules (
                    account_id TEXT NOT NULL,
                    id TEXT NOT NULL,
                    name TEXT NOT NULL DEFAULT '',
                    enabled INTEGER NOT NULL DEFAULT 1,
                    match_json TEXT NOT NULL DEFAULT '{}',
                    actions_json TEXT NOT NULL DEFAULT '{}',
                    since_uid INTEGER NOT NULL DEFAULT 0,
                    position INTEGER NOT NULL DEFAULT 0,
                    updated_at TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (account_id, id)
                );",
            )
            .unwrap();
            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "im-r3r",
                    email: "r@imap.example",
                    username: "r@imap.example",
                    profile: "custom",
                    imap_host: "127.0.0.1",
                    imap_port: 143,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "password",
                    mail_transport: "imap",
                    display_name: Some("IMAP"),
                    created_at: 1000,
                },
                Some(&[
                    (
                        "INBOX".to_owned(),
                        "INBOX".to_owned(),
                        Some("inbox".to_owned()),
                        None,
                    ),
                    (
                        "Junk".to_owned(),
                        "Junk".to_owned(),
                        Some("junkemail".to_owned()),
                        None,
                    ),
                ]),
                false,
            )
            .unwrap();
            db.execute(
                "UPDATE folders SET uid_validity = 88, uid_cursor = 500, synced_at = 1000, initial_sync_done = 1
                 WHERE account_id = 'im-r3r' AND path = 'INBOX'",
                [],
            )
            .unwrap();
            db.execute(
                "UPDATE folders SET uid_validity = 66, uid_cursor = 20, synced_at = 1000, initial_sync_done = 1
                 WHERE account_id = 'im-r3r' AND path = 'Junk'",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO inbox_rules (account_id, id, name, enabled, match_json, actions_json, since_uid, position, updated_at)
                 VALUES ('im-r3r', 'r-spam', 'Spam Rule', 1, '{\"from\":\"spam@noisy.example\"}', '{\"markRead\":true,\"moveToId\":\"Junk\"}', 500, 1, '2026-12-10T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        let inbox_uv = Arc::new(std::sync::atomic::AtomicI64::new(89));
        let inbox_uv_srv = Arc::clone(&inbox_uv);
        let inbox_uids = Arc::new(Mutex::new(vec![1i64]));
        let inbox_uids_srv = Arc::clone(&inbox_uids);
        let junk_uids = Arc::new(Mutex::new(Vec::<i64>::new()));
        let junk_uids_srv = Arc::clone(&junk_uids);
        let cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let cmds_srv = Arc::clone(&cmds);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE] ready\r\n");
                let mut selected = "INBOX".to_owned();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    cmds_srv.lock().unwrap().push(cmd.to_owned());
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        if upper.contains("JUNK") {
                            selected = "Junk".to_owned();
                            let cnt = junk_uids_srv.lock().unwrap().len();
                            let _ = s.write_all(
                                format!("* {cnt} EXISTS\r\n* OK [UIDVALIDITY 66] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                    .as_bytes(),
                            );
                        } else {
                            selected = "INBOX".to_owned();
                            let cnt = inbox_uids_srv.lock().unwrap().len();
                            let uv = inbox_uv_srv.load(Ordering::SeqCst);
                            let _ = s.write_all(
                                format!("* {cnt} EXISTS\r\n* OK [UIDVALIDITY {uv}] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                    .as_bytes(),
                            );
                        }
                    } else if upper == "UID SEARCH ALL" {
                        let uids = if selected == "Junk" {
                            junk_uids_srv.lock().unwrap().clone()
                        } else {
                            inbox_uids_srv.lock().unwrap().clone()
                        };
                        let joined = uids
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" ");
                        let search = if joined.is_empty() {
                            "* SEARCH\r\n".to_owned()
                        } else {
                            format!("* SEARCH {joined}\r\n")
                        };
                        let _ = s.write_all(format!("{search}{tag} OK UID SEARCH\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH ") {
                        let uids = if selected == "Junk" {
                            junk_uids_srv.lock().unwrap().clone()
                        } else {
                            inbox_uids_srv.lock().unwrap().clone()
                        };
                        for (idx, uid) in uids.iter().enumerate() {
                            let hdr = format!("From: Spammer <spam@noisy.example>\r\nSubject: Spam {uid}\r\nMessage-ID: <s{uid}@ex>\r\nDate: Wed, 09 Dec 2026 10:00:00 +0000\r\n\r\n");
                            let _ = s.write_all(
                                format!(
                                    "* {} FETCH (UID {uid} FLAGS () RFC822.SIZE 100 BODYSTRUCTURE (\"text\" \"plain\" (\"charset\" \"utf-8\") NIL NIL \"7bit\" 4 1) BODY[HEADER] {{{}}}\r\n{hdr} BODY[TEXT]<0> {{4}}\r\nSpam)\r\n",
                                    idx + 1,
                                    hdr.len()
                                )
                                .as_bytes(),
                            );
                        }
                        let _ = s.write_all(format!("{tag} OK UID FETCH\r\n").as_bytes());
                    } else if upper.starts_with("UID STORE ") {
                        let _ = s.write_all(format!("{tag} OK UID STORE\r\n").as_bytes());
                    } else if upper.starts_with("UID MOVE 1 \"JUNK\"") {
                        inbox_uids_srv.lock().unwrap().retain(|&u| u != 1);
                        junk_uids_srv.lock().unwrap().push(950);
                        // Intentionally omit [COPYUID ...] response code.
                        let _ = s.write_all(format!("{tag} OK UID MOVE completed\r\n").as_bytes());
                    } else if upper.starts_with("LIST ") {
                        let _ = s.write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren \\Junk) \"/\" \"Junk\"\r\n{tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let cfg = json!({ "imapPort": port, "nowMs": 1_765_200_000_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert("im-r3r".to_owned(), "pw".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        fn spam_rule_planner(rules: &Value, msgs: &Value) -> Value {
            let mut actions = Vec::new();
            for rule in rules.as_array().into_iter().flatten() {
                let rid = rule["id"].as_str().unwrap_or("");
                let since = rule["sinceUid"].as_i64().unwrap_or(0);
                for m in msgs.as_array().into_iter().flatten() {
                    let uid = m["uid"].as_i64().unwrap_or(0);
                    if uid > since && m["from_address"].as_str() == Some("spam@noisy.example") {
                        actions.push(json!({
                            "ruleId": rid,
                            "uid": uid,
                            "markRead": true,
                            "moveToId": "Junk"
                        }));
                    }
                }
            }
            Value::Array(actions)
        }

        // 1. INBOX rotates 88 -> 89 with UID 1; rule had since_uid = 500, and UID MOVE omits COPYUID.
        let r1 = list_from_network_with_imap_rule_planner(
            &mut host,
            &json!({ "accountId": "im-r3r", "folderId": "INBOX", "limit": 50 }),
            Some(spam_rule_planner),
        );
        assert_eq!(r1["value"]["success"], true, "{r1}");
        {
            let guard = cmds.lock().unwrap();
            assert!(
                guard.iter().any(|c| c.contains("UID MOVE 1 \"Junk\"")),
                "UIDVALIDITY rotation must reset since_uid=500 so UID 1 is scanned & moved: {guard:?}"
            );
            let db = open_mail_db(Some(&dir)).unwrap();
            let since_uid: i64 = db
                .query_row(
                    "SELECT since_uid FROM inbox_rules WHERE account_id = 'im-r3r' AND id = 'r-spam'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                since_uid, 1,
                "since_uid must reset on UIDVALIDITY rotation and advance to new epoch max UID 1"
            );
            let orphan_zero_cnt: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = 'im-r3r' AND uid = 0",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                orphan_zero_cnt, 0,
                "missing COPYUID must not leave an orphan uid=0 row in destination folder"
            );
            let (junk_cursor, junk_done): (i64, i64) = db
                .query_row(
                    "SELECT uid_cursor, initial_sync_done FROM folders WHERE account_id = 'im-r3r' AND path = 'Junk'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                (junk_cursor, junk_done),
                (0, 0),
                "missing COPYUID must mark destination folder for resync"
            );
        }

        // 2. Syncing Junk pulls UID 950 with zero uid=0 orphan duplicates.
        let r2 = list_from_network_with_imap_rule_planner(
            &mut host,
            &json!({ "accountId": "im-r3r", "folderId": "Junk", "limit": 50 }),
            None,
        );
        assert_eq!(r2["value"]["success"], true, "{r2}");
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let junk_rows: Vec<(i64, i64)> = {
                let mut stmt = db
                    .prepare("SELECT uid, uid_validity FROM messages WHERE account_id = 'im-r3r' AND folder_path = 'Junk'")
                    .unwrap();
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap()
                    .filter_map(Result::ok)
                    .collect()
            };
            assert_eq!(junk_rows, vec![(950, 66)]);
        }

        // 3. Direct execute_imap_on_sync_rules query must filter messages by uid_validity = eff_uv.
        {
            let mut db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
            let account = account_by_id(&db, "im-r3r").unwrap();
            db.execute(
                "UPDATE inbox_rules SET since_uid = 0 WHERE account_id = 'im-r3r' AND id = 'r-spam'",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, from_address, date_iso, list_sort_ts, unread)
                 VALUES ('im-r3r:imap:88:777', 'im-r3r', 'INBOX', 777, 88, 't777', 'Old Epoch', 'old', 'spam@noisy.example', 'spam@noisy.example', '2026-12-08T10:00:00Z', 1000, 1),
                        ('im-r3r:imap:89:2', 'im-r3r', 'INBOX', 2, 89, 't2', 'New Epoch', 'new', 'safe@ok.example', 'safe@ok.example', '2026-12-09T10:00:00Z', 2000, 1)",
                [],
            )
            .unwrap();
            static SEEN_UIDS: Mutex<Vec<i64>> = Mutex::new(Vec::new());
            SEEN_UIDS.lock().unwrap().clear();
            fn capture_planner(_rules: &Value, msgs: &Value) -> Value {
                let mut g = SEEN_UIDS.lock().unwrap();
                for m in msgs.as_array().into_iter().flatten() {
                    if let Some(u) = m["uid"].as_i64() {
                        g.push(u);
                    }
                }
                Value::Array(Vec::new())
            }
            let all_set: HashSet<i64> = [2].into_iter().collect();
            execute_imap_on_sync_rules(
                &mut host,
                &mut db,
                &account,
                "INBOX",
                89,
                &all_set,
                &[],
                capture_planner,
            );
            assert_eq!(
                *SEEN_UIDS.lock().unwrap(),
                vec![2],
                "execute_imap_on_sync_rules must only evaluate messages matching current uid_validity=89"
            );
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r3_w2a_imap_multiline_bodystructure_literal_and_rfc822_size_section_header() {
        use std::io::{BufRead, BufReader as StdBufReader, Write};

        // 1. Token-boundary classification in parse_fetch_literal_header
        assert!(matches!(
            parse_fetch_literal_header("* 1 FETCH (UID 10 RFC822.SIZE 4096 BODY[1.2] {12}"),
            Some((12, FetchLiteralKind::Section(ref s))) if s == "1.2"
        ));
        assert!(matches!(
            parse_fetch_literal_header(
                "* 1 FETCH (UID 10 RFC822.SIZE 4096 BODYSTRUCTURE (\"application\" \"pdf\" (\"name\" {12}"
            ),
            Some((12, FetchLiteralKind::Other))
        ));
        assert!(matches!(
            parse_fetch_literal_header(
                "* 1 FETCH (UID 10 BODY[HEADER] NIL BODYSTRUCTURE (\"text\" \"plain\" (\"name\" {12}"
            ),
            Some((12, FetchLiteralKind::Other))
        ));
        assert!(matches!(
            parse_fetch_literal_header("* 1 FETCH (UID 10 RFC822.SIZE 4096 BODY[HEADER] {100}"),
            Some((100, FetchLiteralKind::Header))
        ));
        assert!(matches!(
            parse_fetch_literal_header("* 1 FETCH (UID 10 RFC822.SIZE 4096 BODY[TEXT]<0> {200}"),
            Some((200, FetchLiteralKind::Text))
        ));
        assert!(matches!(
            parse_fetch_literal_header("* 1 FETCH (UID 10 RFC822.SIZE 4096 RFC822 {4096}"),
            Some((4096, FetchLiteralKind::Full))
        ));
        assert!(matches!(
            parse_fetch_literal_header("* 1 FETCH (UID 10 RFC822.SIZE 4096 BODY[] {4096}"),
            Some((4096, FetchLiteralKind::Full))
        ));

        // 1b. read_imap_fetch_items_bounded handles RFC822.SIZE + BODY[1.2] {12} on same line
        //     and multi-line BODYSTRUCTURE literal containing spaces & parentheses.
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let section_wire = concat!(
                "* 1 FETCH (UID 10 RFC822.SIZE 4096 BODY[1.2] {12}\r\n",
                "HELLO-PART12)\r\n",
                "A003 OK UID FETCH\r\n"
            );
            let mut rdr = tokio::io::BufReader::new(section_wire.as_bytes());
            let (ok, items) = rt
                .block_on(read_imap_fetch_items_bounded(&mut rdr, "A003", 1024 * 1024))
                .unwrap();
            assert!(ok);
            assert_eq!(items.len(), 1);
            assert!(!items[0].fetched_full);
            assert_eq!(
                items[0].sections.get("1.2").map(Vec::as_slice),
                Some(b"HELLO-PART12".as_slice())
            );

            let bs_wire = concat!(
                "* 1 FETCH (UID 11 RFC822.SIZE 999 BODYSTRUCTURE ((\"text\" \"plain\" (\"charset\" \"utf-8\") NIL NIL \"7bit\" 10 1)(\"application\" \"pdf\" (\"name\" {14}\r\n",
                "report (1).pdf) NIL NIL \"base64\" 512) \"mixed\") BODY[HEADER] {20}\r\n",
                "Subject: Quoted BS\r\n)\r\n",
                "A004 OK UID FETCH\r\n"
            );
            let mut rdr2 = tokio::io::BufReader::new(bs_wire.as_bytes());
            let (ok2, items2) = rt
                .block_on(read_imap_fetch_items_bounded(
                    &mut rdr2,
                    "A004",
                    1024 * 1024,
                ))
                .unwrap();
            assert!(ok2);
            assert_eq!(items2.len(), 1);
            assert!(!items2[0].fetched_full);
            let bs_atts =
                extract_bodystructure_attachments(items2[0].bodystructure.as_deref().unwrap_or(""));
            assert_eq!(bs_atts.len(), 1);
            assert_eq!(bs_atts[0]["filename"], "report (1).pdf");
        }

        // 2. Live sync with multi-line BODYSTRUCTURE {12} literal + truncated BODY[TEXT]<0>
        let dir = std::env::temp_dir().join(format!("morrow-r3w2a-bslit-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let mut db = init_test_mail_db(&dir);
            ensure_folder_sync_columns(&db);
            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "im-bs",
                    email: "bs@imap.example",
                    username: "bs@imap.example",
                    profile: "custom",
                    imap_host: "127.0.0.1",
                    imap_port: 143,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "password",
                    mail_transport: "imap",
                    display_name: Some("IMAP"),
                    created_at: 1000,
                },
                Some(&[(
                    "INBOX".to_owned(),
                    "INBOX".to_owned(),
                    Some("inbox".to_owned()),
                    None,
                )]),
                false,
            )
            .unwrap();
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK imap-bs\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper == "UID SEARCH ALL" {
                        let _ = s.write_all(
                            format!("* SEARCH 10\r\n{tag} OK UID SEARCH\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH ") {
                        let hdr = "From: Alice <a@example>\r\nSubject: Multiline BS\r\nMessage-ID: <m10@ex>\r\nContent-Type: multipart/mixed; boundary=\"bnd\"\r\nDate: Wed, 09 Dec 2026 10:00:00 +0000\r\n\r\n";
                        let body_snippet = format!(
                            "--bnd\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}",
                            "A".repeat(MAX_IMAP_BODY_SNIPPET_BYTES - 60)
                        );
                        // BODYSTRUCTURE contains {12} literal for filename ("report-1.pdf" = 12 bytes)
                        let _ = s.write_all(
                            format!(
                                "* 1 FETCH (UID 10 FLAGS () RFC822.SIZE 50000 BODYSTRUCTURE ((\"text\" \"plain\" (\"charset\" \"utf-8\") NIL NIL \"7bit\" 16000 1)(\"application\" \"pdf\" (\"name\" {{12}}\r\nreport-1.pdf) NIL NIL \"base64\" 32000) \"mixed\") BODY[HEADER] {{{}}}\r\n{hdr} BODY[TEXT]<0> {{{}}}\r\n{body_snippet})\r\n{tag} OK UID FETCH\r\n",
                                hdr.len(),
                                body_snippet.len(),
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("LIST ") {
                        let _ = s.write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let cfg = json!({ "imapPort": port, "nowMs": 1_765_200_000_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert("im-bs".to_owned(), "pw".to_owned());
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        let r = list_from_network(
            &mut host,
            &json!({ "accountId": "im-bs", "folderId": "INBOX", "limit": 50 }),
        );
        assert_eq!(r["value"]["success"], true, "{r}");

        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let (body_complete, has_att, att_json): (i64, i64, String) = db
                .query_row(
                    "SELECT body_complete, has_attachments, attachments_json FROM messages WHERE account_id = 'im-bs' AND uid = 10",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                body_complete, 0,
                "truncated snippet with BODYSTRUCTURE literal must NOT be marked body_complete=1"
            );
            assert_eq!(
                has_att, 1,
                "BODYSTRUCTURE attachment with {{12}} literal must be preserved"
            );
            assert!(
                att_json.contains("report-1.pdf"),
                "expected report-1.pdf in attachments_json, got {att_json}"
            );
        }

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r3_w2a_gmail_multipage_bootstrap_locks_initial_watermark_against_concurrent_updates() {
        let dir = std::env::temp_dir().join(format!("morrow-r3w2a-gmail-boot-{}", random_hex(6)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"test-cid.apps.googleusercontent.com","client_secret":"test-sec","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token"}}"#,
        )
        .unwrap();
        {
            let mut db = init_test_mail_db(&dir);
            ensure_folder_sync_columns(&db);
            upsert_account_and_folders(
                &mut db,
                false,
                &UpsertAccountInput {
                    id: "g-boot",
                    email: "boot@gmail.example",
                    username: "boot@gmail.example",
                    profile: "gmail",
                    imap_host: "",
                    imap_port: 0,
                    imap_tls: false,
                    smtp_host: "",
                    smtp_port: 0,
                    smtp_tls: false,
                    delimiter: "/",
                    auth_kind: "oauth2",
                    mail_transport: "gmail_api",
                    display_name: Some("Gmail"),
                    created_at: 1000,
                },
                Some(&[(
                    "INBOX".to_owned(),
                    "Inbox".to_owned(),
                    Some("inbox".to_owned()),
                    Some("INBOX".to_owned()),
                )]),
                true,
            )
            .unwrap();
            // Seed a stale cached row that should be pruned once full multi-page bootstrap completes.
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread, gmail_id)
                 VALUES ('g-boot:gm-stale', 'g-boot', 'INBOX', 1, 1, 'ts', 'Stale', 's', 'a@ex', '2026-12-08T00:00:00Z', 100, 0, 'gm-stale')",
                [],
            )
            .unwrap();
        }

        let profile_returns_hid = Arc::new(AtomicBool::new(true));
        let profile_returns_hid_srv = Arc::clone(&profile_returns_hid);
        let start_history_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let start_history_srv = Arc::clone(&start_history_seen);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            use std::io::Write as _;
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut tcp, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                let (head, _) = read_http_req_raw(&mut tcp);
                let target = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = if target.contains("/profile") {
                    if profile_returns_hid_srv.load(Ordering::SeqCst) {
                        json!({
                            "emailAddress": "boot@gmail.example",
                            "historyId": "1000"
                        })
                        .to_string()
                    } else {
                        json!({
                            "emailAddress": "boot@gmail.example"
                        })
                        .to_string()
                    }
                } else if target.contains("/messages?") {
                    if target.contains("pageToken=boot-p2") {
                        json!({
                            "messages": [{ "id": "gm-old-p2" }]
                        })
                        .to_string()
                    } else {
                        json!({
                            "messages": [{ "id": "gm-p1" }],
                            "nextPageToken": "boot-p2"
                        })
                        .to_string()
                    }
                } else if target.contains("/messages/gm-p1") {
                    json!({
                        "id": "gm-p1",
                        "threadId": "t-p1",
                        "historyId": "1000",
                        "labelIds": ["INBOX", "UNREAD"],
                        "internalDate": "1765200001000",
                        "snippet": "Page 1",
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": "Page 1" },
                                { "name": "From", "value": "A <a@ex>" },
                                { "name": "Date", "value": "Wed, 09 Dec 2026 10:00:00 +0000" }
                            ]
                        }
                    })
                    .to_string()
                } else if target.contains("/messages/gm-old-p2") {
                    // Older page message modified concurrently after Page 1 (higher historyId 1060).
                    // Meanwhile gm-new arrived at historyId 1050 between Page 1 and Page 2.
                    json!({
                        "id": "gm-old-p2",
                        "threadId": "t-p2",
                        "historyId": "1060",
                        "labelIds": ["INBOX"],
                        "internalDate": "1765100001000",
                        "snippet": "Older page 2",
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": "Old Page 2" },
                                { "name": "From", "value": "B <b@ex>" },
                                { "name": "Date", "value": "Tue, 08 Dec 2026 10:00:00 +0000" }
                            ]
                        }
                    })
                    .to_string()
                } else if target.contains("/messages/gm-new") {
                    json!({
                        "id": "gm-new",
                        "threadId": "t-new",
                        "historyId": "1050",
                        "labelIds": ["INBOX", "UNREAD"],
                        "internalDate": "1765200050000",
                        "snippet": "Concurrent arrival",
                        "payload": {
                            "headers": [
                                { "name": "Subject", "value": "Concurrent New Mail" },
                                { "name": "From", "value": "C <c@ex>" },
                                { "name": "Date", "value": "Wed, 09 Dec 2026 10:05:00 +0000" }
                            ]
                        }
                    })
                    .to_string()
                } else if target.contains("/history?") {
                    let start_hid = target
                        .split("startHistoryId=")
                        .nth(1)
                        .and_then(|s| s.split('&').next())
                        .unwrap_or("");
                    start_history_srv.lock().unwrap().push(start_hid.to_owned());
                    let start_num: u64 = start_hid.parse().unwrap_or(0);
                    if start_num <= 1050 {
                        json!({
                            "history": [{
                                "id": "1050",
                                "messagesAdded": [{ "message": { "id": "gm-new", "labelIds": ["INBOX", "UNREAD"] } }]
                            }],
                            "historyId": "1060"
                        })
                        .to_string()
                    } else {
                        json!({
                            "history": [],
                            "historyId": "1060"
                        })
                        .to_string()
                    }
                } else {
                    json!({ "messages": [] }).to_string()
                };
                let _ = tcp.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let cfg = json!({ "gmailPort": port, "nowMs": 1_765_200_100_000_i64 }).to_string();
        let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
        let mut secrets = HashMap::new();
        secrets.insert(
            "g-boot".to_owned(),
            json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-boot",
                "refreshToken": "rt-boot",
                "expiresAtMs": 9_999_999_999_999_i64,
                "googleClientId": "test-cid.apps.googleusercontent.com",
                "grantedScopes": "https://www.googleapis.com/auth/gmail.modify"
            })
            .to_string(),
        );
        let mut host = LocalTestHost {
            dir: dir.clone(),
            secrets,
            events: Vec::new(),
        };
        set_online(true);

        // 1. Multi-page bootstrap completes; initial watermark must stay at 1000 (not 1060 from Page 2)
        //    and both Page 1 + Page 2 remain while stale gm-stale is pruned.
        let r1 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-boot", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
        );
        assert_eq!(r1["value"]["success"], true, "{r1}");
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let st = load_gmail_folder_sync_state(&db, "g-boot", "INBOX");
            assert!(st.initial_sync_done);
            assert_eq!(
                st.history_id, "1000",
                "subsequent older bootstrap page must not overwrite initial watermark"
            );
            let gids: Vec<String> = {
                let mut stmt = db
                    .prepare("SELECT gmail_id FROM messages WHERE account_id = 'g-boot' ORDER BY gmail_id")
                    .unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .filter_map(Result::ok)
                    .collect()
            };
            assert_eq!(gids, vec!["gm-old-p2", "gm-p1"]);
        }

        // 2. Subsequent incremental sync starts from 1000 and picks up gm-new (1050).
        let r2 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-boot", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
        );
        assert_eq!(r2["value"]["success"], true, "{r2}");
        {
            let seen = start_history_seen.lock().unwrap();
            assert_eq!(seen.as_slice(), &["1000".to_owned()]);
            let db = open_mail_db(Some(&dir)).unwrap();
            let has_new: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = 'g-boot' AND gmail_id = 'gm-new'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                has_new, 1,
                "concurrent mail between bootstrap pages must be synced"
            );
        }

        // 3. Fallback when /profile omits historyId: Page 1 anchors 1000 and Page 2 (1060)
        //    must still not overwrite the initial watermark.
        profile_returns_hid.store(false, Ordering::SeqCst);
        start_history_seen.lock().unwrap().clear();
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            save_gmail_folder_sync_state(
                &db,
                "g-boot",
                "INBOX",
                &crate::storage::GmailFolderSyncState::default(),
                1_765_200_110_000,
            );
            db.execute("DELETE FROM messages WHERE account_id = 'g-boot'", [])
                .unwrap();
        }
        let r3 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-boot", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
        );
        assert_eq!(r3["value"]["success"], true, "{r3}");
        {
            let db = open_mail_db(Some(&dir)).unwrap();
            let st = load_gmail_folder_sync_state(&db, "g-boot", "INBOX");
            assert_eq!(st.history_id, "1000");
        }
        let r4 = list_from_network(
            &mut host,
            &json!({ "accountId": "g-boot", "folderId": "INBOX", "syncHorizonDays": 30, "limit": 50 }),
        );
        assert_eq!(r4["value"]["success"], true, "{r4}");
        assert_eq!(
            start_history_seen.lock().unwrap().as_slice(),
            &["1000".to_owned()]
        );

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r3_w2b_live_lookup_rejects_ssrf_redirect_and_idle_aborts_oversized_unterminated_line() {
        // 1. LiveLookup::xml must NOT follow a 302 redirect to http://127.0.0.1:<trap_port>
        let trap_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let trap_port = trap_listener.local_addr().unwrap().port();
        let trap_hits = Arc::new(AtomicU64::new(0));
        let trap_hits_srv = Arc::clone(&trap_hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_trap = Arc::clone(&stop);
        trap_listener.set_nonblocking(true).unwrap();
        let trap_srv = std::thread::spawn(move || {
            while !stop_trap.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = trap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                trap_hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = read_http_req_raw(&mut s);
                let xml = r#"<clientConfig><incomingServer type="imap"><hostname>imap.trap.test</hostname><socketType>SSL</socketType></incomingServer></clientConfig>"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    xml.len(),
                    xml
                );
                let _ = std::io::Write::write_all(&mut s, resp.as_bytes());
            }
        });

        let auto_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let auto_port = auto_listener.local_addr().unwrap().port();
        let stop_auto = Arc::clone(&stop);
        auto_listener.set_nonblocking(true).unwrap();
        let auto_srv = std::thread::spawn(move || {
            while !stop_auto.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = auto_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = read_http_req_raw(&mut s);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{trap_port}/secret.xml\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = std::io::Write::write_all(&mut s, resp.as_bytes());
            }
        });

        {
            let cfg = json!({ "autoconfigPort": auto_port }).to_string();
            let _env = EnvVarGuard::set("MORROW_MAIL_TEST_LOOPBACK_JSON", Some(&cfg));
            let res = discover_mail(&json!({ "email": "alice@example.test" }));
            assert_eq!(res["value"]["data"], Value::Null);
            assert_eq!(
                trap_hits.load(Ordering::SeqCst),
                0,
                "autoconfig redirect to 127.0.0.1 must be rejected before connecting"
            );
        }
        stop.store(true, Ordering::SeqCst);
        auto_srv.join().unwrap();
        trap_srv.join().unwrap();

        // 1b. Validate hop resolver rejects private/loopback/link-local/CGNAT/ULA/IPv4-mapped IPs,
        //     accepts public IPs, and allows valid HTTPS redirects up to 4 hops (rejecting >4).
        for bad_ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            let parsed_ip: IpAddr = bad_ip.parse().unwrap();
            assert!(
                validate_autoconfig_hop_url_with_resolver(
                    "https://autoconfig.rebind.test/mail/config-v1.1.xml",
                    |_h, p| Some(vec![SocketAddr::new(parsed_ip, p)]),
                )
                .is_none(),
                "private/non-public IP {bad_ip} must be rejected"
            );
        }
        assert!(validate_autoconfig_hop_url_with_resolver(
            "https://autoconfig.rebind.test/mail/config-v1.1.xml",
            |_h, p| Some(vec![SocketAddr::new("93.184.216.34".parse().unwrap(), p)]),
        )
        .is_some());
        let (normalized_url, normalized_host, _) = validate_autoconfig_hop_url_with_resolver(
            "https://autoconfig.rebind.test./mail/config-v1.1.xml",
            |_h, p| Some(vec![SocketAddr::new("93.184.216.34".parse().unwrap(), p)]),
        )
        .expect("trailing-dot public host should normalize without resolve_to_addrs mismatch");
        assert_eq!(normalized_url.host_str(), Some(normalized_host.as_str()));
        assert_eq!(
            normalized_url.as_str(),
            "https://autoconfig.rebind.test/mail/config-v1.1.xml"
        );
        assert!(validate_autoconfig_hop_url_with_resolver(
            "https://169.254.169.254/latest/meta-data",
            |_h, p| Some(vec![SocketAddr::new("93.184.216.34".parse().unwrap(), p)]),
        )
        .is_none());
        assert!(validate_autoconfig_hop_url_with_resolver(
            "https://0x7f.0.0.1/mail/config-v1.1.xml",
            |_h, p| Some(vec![SocketAddr::new("93.184.216.34".parse().unwrap(), p)]),
        )
        .is_none());

        // Valid HTTPS redirect chain (2 hops <= 4) succeeds; 5 redirects (> 4) fails.
        let redir_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let redir_port = redir_listener.local_addr().unwrap().port();
        let redir_stop = Arc::new(AtomicBool::new(false));
        let redir_stop_srv = Arc::clone(&redir_stop);
        redir_listener.set_nonblocking(true).unwrap();
        let redir_srv = std::thread::spawn(move || {
            while !redir_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = redir_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let (req_line, _) = read_http_req_raw(&mut s);
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let resp = if target.starts_with("/mail/config-v1.1.xml") {
                    "HTTP/1.1 302 Found\r\nLocation: https://autoconfig.hop2.test/final.xml\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
                } else if target == "/final.xml" {
                    let xml = r#"<clientConfig><incomingServer type="imap"><hostname>imap.valid.test</hostname><socketType>SSL</socketType></incomingServer></clientConfig>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    )
                } else if let Some(rest) = target.strip_prefix("/loop/") {
                    let n: usize = rest.parse().unwrap_or(0);
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: https://autoconfig.hop.test/loop/{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        n + 1
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                };
                let _ = std::io::Write::write_all(&mut s, resp.as_bytes());
            }
        });
        {
            let mut lookup = LiveLookup {
                overrides: TestLoopbackEndpoints {
                    autoconfig_port: Some(redir_port),
                    ..Default::default()
                },
            };
            let ok_redir = lookup.xml(
                "https://autoconfig.example.test/mail/config-v1.1.xml?emailaddress=a@example.test",
                3_000,
            );
            assert!(
                ok_redir.is_some(),
                "valid 1-hop HTTPS redirect must succeed"
            );
            assert_eq!(
                ok_redir.unwrap().0,
                "https://autoconfig.hop2.test/final.xml"
            );
            assert!(
                lookup
                    .xml("https://autoconfig.example.test/loop/0", 3_000)
                    .is_none(),
                ">4 redirect hops must be rejected"
            );
        }
        redir_stop.store(true, Ordering::SeqCst);
        redir_srv.join().unwrap();

        // 2. Oversized unterminated stream in IDLE must abort immediately without waiting for renew_ms.
        let idle_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let idle_port = idle_listener.local_addr().unwrap().port();
        let (idle_tx, idle_rx) = std::sync::mpsc::channel::<()>();
        let idle_srv = std::thread::spawn(move || {
            use std::io::{BufRead as _, BufReader as StdBufReader, Write as _};
            let (mut stream, _) = idle_listener.accept().unwrap();
            let mut rd = StdBufReader::new(stream.try_clone().unwrap());
            let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let t = line.trim();
                let tag = t.split_whitespace().next().unwrap_or("A001");
                if t.contains("LOGIN") || t.contains("SELECT") {
                    let _ = stream.write_all(format!("{tag} OK done\r\n").as_bytes());
                    let _ = stream.flush();
                } else if t.ends_with("IDLE") {
                    let _ = stream.write_all(b"+ idling\r\n");
                    let _ = stream.write_all(b"* OK ");
                    let _ = stream.write_all(&vec![b'X'; 128 * 1024]);
                    let _ = stream.flush();
                    let _ = idle_rx.recv_timeout(Duration::from_secs(5));
                    break;
                }
                line.clear();
            }
        });

        let target = ImapIdleTarget {
            account_id: "im-idle-flood".to_owned(),
            imap_host: "127.0.0.1".to_owned(),
            effective_port: idle_port,
            configured_port: idle_port,
            imap_tls: false,
            is_loopback: true,
            is_oauth2: false,
            auth_cmd: "A001 LOGIN u pw\r\n".to_owned(),
            used_oauth_token: None,
        };
        let rt = tokio_rt().unwrap();
        let cancel = ImapIdleCancelHandle::default();
        let started = std::time::Instant::now();
        let reason = rt.block_on(run_imap_inbox_idle_once(&target, 5_000, &cancel));
        let _ = idle_tx.send(());
        assert!(
            matches!(reason, ImapIdleStopReason::TransientError(_)),
            "oversized unterminated IDLE line must stop with TransientError, got {reason:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "oversized unterminated IDLE line must abort immediately (took {:?})",
            started.elapsed()
        );
        idle_srv.join().unwrap();

        // 3. Partial line stall during IDLE triggers line-level timeout (60ms) before renew_ms (5s).
        let stall_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let stall_port = stall_listener.local_addr().unwrap().port();
        let (stall_tx, stall_rx) = std::sync::mpsc::channel::<()>();
        let stall_srv = std::thread::spawn(move || {
            use std::io::{BufRead as _, BufReader as StdBufReader, Write as _};
            let (mut stream, _) = stall_listener.accept().unwrap();
            let mut rd = StdBufReader::new(stream.try_clone().unwrap());
            let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let t = line.trim();
                let tag = t.split_whitespace().next().unwrap_or("A001");
                if t.contains("LOGIN") || t.contains("SELECT") {
                    let _ = stream.write_all(format!("{tag} OK done\r\n").as_bytes());
                    let _ = stream.flush();
                } else if t.ends_with("IDLE") {
                    let _ = stream.write_all(b"+ idling\r\n");
                    let _ = stream.write_all(b"* 1");
                    let _ = stream.flush();
                    let _ = stall_rx.recv_timeout(Duration::from_secs(5));
                    break;
                }
                line.clear();
            }
        });
        let stall_target = ImapIdleTarget {
            effective_port: stall_port,
            configured_port: stall_port,
            ..target.clone()
        };
        let started_stall = std::time::Instant::now();
        let stall_reason = rt.block_on(run_imap_inbox_idle_once_with_line_timeout(
            &stall_target,
            5_000,
            &cancel,
            Duration::from_millis(60),
        ));
        let _ = stall_tx.send(());
        assert!(
            matches!(stall_reason, ImapIdleStopReason::TransientError(ref m) if m.contains("timed out")),
            "partial IDLE line stall must hit line-level timeout, got {stall_reason:?}"
        );
        assert!(started_stall.elapsed() < Duration::from_secs(2));
        stall_srv.join().unwrap();

        // 4. Excessive IDLE line flood (> MAX_IMAP_IDLE_LINES) stops cleanly instead of looping forever.
        let spam_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let spam_port = spam_listener.local_addr().unwrap().port();
        let (spam_tx, spam_rx) = std::sync::mpsc::channel::<()>();
        let spam_srv = std::thread::spawn(move || {
            use std::io::{BufRead as _, BufReader as StdBufReader, Write as _};
            let (mut stream, _) = spam_listener.accept().unwrap();
            let mut rd = StdBufReader::new(stream.try_clone().unwrap());
            let _ = stream.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
            let mut line = String::new();
            let mut idle_tag = "A003".to_owned();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let t = line.trim();
                let tag = t.split_whitespace().next().unwrap_or("A001");
                if t.contains("LOGIN") || t.contains("SELECT") {
                    let _ = stream.write_all(format!("{tag} OK done\r\n").as_bytes());
                    let _ = stream.flush();
                } else if t.ends_with("IDLE") {
                    idle_tag = tag.to_owned();
                    let _ = stream.write_all(b"+ idling\r\n");
                    for _ in 0..(MAX_IMAP_IDLE_LINES + 10) {
                        if stream.write_all(b"* OK keepalive\r\n").is_err() {
                            break;
                        }
                    }
                    let _ = stream.flush();
                } else if t == "DONE" {
                    let _ =
                        stream.write_all(format!("{idle_tag} OK IDLE terminated\r\n").as_bytes());
                    let _ = stream.flush();
                } else if t.contains("LOGOUT") {
                    let _ = stream.write_all(format!("{tag} OK bye\r\n").as_bytes());
                    let _ = stream.flush();
                    break;
                }
                line.clear();
            }
            let _ = spam_rx.recv_timeout(Duration::from_secs(5));
        });
        let spam_target = ImapIdleTarget {
            effective_port: spam_port,
            configured_port: spam_port,
            ..target
        };
        let spam_reason = rt.block_on(run_imap_inbox_idle_once(&spam_target, 5_000, &cancel));
        let _ = spam_tx.send(());
        assert!(
            matches!(spam_reason, ImapIdleStopReason::TransientError(ref m) if m.contains("line limit")),
            "excessive IDLE lines must stop at line budget, got {spam_reason:?}"
        );
        spam_srv.join().unwrap();

        // 5. Bounded line readers for IMAP tagged & SMTP replies abort immediately on oversized unterminated stream.
        let oversized_imap: Vec<u8> = vec![b'B'; MAX_IMAP_RESPONSE_BYTES + 1024];
        let mut imap_rdr = BufReader::new(&oversized_imap[..]);
        let imap_res = rt.block_on(read_imap_tagged_bounded_timeout(
            &mut imap_rdr,
            "A001",
            Duration::from_secs(2),
        ));
        assert!(imap_res.is_err());

        let oversized_smtp: Vec<u8> = vec![b'2'; MAX_IMAP_PROTOCOL_LINE_BYTES + 1024];
        let mut smtp_rdr = BufReader::new(&oversized_smtp[..]);
        let smtp_res = rt.block_on(read_smtp_reply_lines_async(&mut smtp_rdr));
        assert!(smtp_res.is_none());
    }
}
