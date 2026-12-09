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
    check_regular_file_metadata, cleanup_submitted_draft, fail, fail_redacted, fail_send,
    fail_with, file_sent_message_locally, folders_for, gmail_migration_blockers, list_from_cache,
    now_iso_utc, now_ms, ok, open_mail_db, random_hex, reconcile_gmail_folder_sync,
    record_unknown_delivery_recovery, set_auth_error, set_folder_provider_id, table_columns,
    table_exists, upsert_account_and_folders, validate_outgoing_from, AccountRecord, FolderSpec,
    OutboxJournal, OutboxState, SentMessageLocal, SyncedMessage, UpsertAccountInput,
};
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_mail_client::oauth_flow::{
    assert_microsoft_resource_scopes, assert_microsoft_token_usage, build_authorize_url,
    exchange_loopback, refresh_loopback, validate_google_client_id, AuthorizeUrlRequest,
    ImapLoginRetry, LoopbackCallbackServer, Provider, Purpose, ResourceTarget, StoredOAuthGrant,
    TokenExchangeRequest,
};
use reqwest::redirect::Policy;
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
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

async fn connect_mail_stream(
    host: &str,
    port: u16,
    use_tls: bool,
    is_loopback_test: bool,
) -> Result<Box<dyn AsyncMailStream>, String> {
    let addr = if is_loopback_test {
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    } else {
        (host, port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut it| it.next())
            .ok_or_else(|| format!("Could not resolve mail server {host}."))?
    };
    let tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr))
        .await
        .map_err(|_| "Timed out connecting to mail server.".to_owned())?
        .map_err(|_| "Could not connect to mail server.".to_owned())?;
    if !use_tls || is_loopback_test {
        return Ok(Box::new(tcp));
    }
    let connector = tls_connector()?;
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| "Invalid mail server hostname.".to_owned())?;
    let tls = tokio::time::timeout(Duration::from_secs(10), connector.connect(server_name, tcp))
        .await
        .map_err(|_| "Mail server TLS handshake timed out.".to_owned())?
        .map_err(|_| "Mail server TLS certificate verification failed.".to_owned())?;
    Ok(Box::new(tls))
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
        let target_url = if let Some(port) = self.overrides.autoconfig_port {
            let parsed = Url::parse(raw_url).ok()?;
            let pq = match parsed.query() {
                Some(q) => format!("{}?{q}", parsed.path()),
                None => parsed.path().to_owned(),
            };
            format!("http://127.0.0.1:{port}{pq}")
        } else {
            raw_url.to_owned()
        };
        let session = HttpSession::new(
            Duration::from_millis(timeout_ms),
            Policy::limited(4),
            self.overrides.autoconfig_port.is_none(),
        )
        .ok()?;
        session.block_on(async {
            let resp = session
                .client()
                .get(&target_url)
                .header("accept", "application/xml, text/xml")
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let final_url = if self.overrides.autoconfig_port.is_some() {
                raw_url.to_owned()
            } else {
                resp.url().to_string()
            };
            let body = read_bounded_text(resp, MAX_HTTP_BODY_BYTES).await.ok()?;
            Some((final_url, body))
        })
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

fn parse_imap_list_line(line: &str) -> Option<(String, String, Option<String>)> {
    // Format: * LIST (\HasNoChildren) "/" "INBOX"  or  * LIST () "/" INBOX
    let rest = line.strip_prefix("* LIST ")?;
    let attr_start = rest.find('(')?;
    let attr_end = rest[attr_start + 1..].find(')')? + attr_start + 1;
    let attrs = rest[attr_start + 1..attr_end].to_owned();
    let after_attrs = rest[attr_end + 1..].trim_start();
    let (delim, after_delim) = if let Some(q) = after_attrs.strip_prefix('"') {
        let end = q.find('"')?;
        (q[..end].to_owned(), q[end + 1..].trim_start())
    } else {
        let rem = after_attrs.strip_prefix("NIL")?;
        ("/".to_owned(), rem.trim_start())
    };
    let mailbox = after_delim.trim().trim_matches('"').to_owned();
    if mailbox.is_empty() {
        return None;
    }
    let well_known = infer_well_known_folder(&mailbox, &attrs);
    Some((mailbox, delim, well_known))
}

async fn read_imap_tagged<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let prefix = format!("{tag} ");
    for _ in 0..512 {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .map_err(|_| "IMAP server timed out.".to_owned())?
            .map_err(|_| "IMAP connection closed unexpectedly.".to_owned())?;
        if n == 0 {
            return Err("IMAP server closed the connection.".to_owned());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
        if trimmed.starts_with(&prefix) {
            if !trimmed.starts_with(&format!("{tag} OK")) {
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

async fn imap_verify_and_list(
    host: &str,
    port: u16,
    tls: bool,
    is_loopback: bool,
    username: &str,
    password: &str,
) -> Result<(String, Vec<FolderSpec>), String> {
    if username.contains(['\r', '\n']) || password.contains(['\r', '\n']) {
        return Err("Credentials contain unsupported line breaks.".to_owned());
    }
    let stream = connect_mail_stream(host, port, tls, is_loopback).await?;
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = BufReader::new(rd);

    let mut greeting = String::new();
    reader
        .read_line(&mut greeting)
        .await
        .map_err(|_| "IMAP greeting failed.".to_owned())?;
    if !greeting.starts_with("* OK") {
        return Err("IMAP server did not greet with OK.".to_owned());
    }

    let login_cmd = format!(
        "A001 LOGIN \"{}\" \"{}\"\r\n",
        username.replace('"', "\\\""),
        password.replace('"', "\\\"")
    );
    wr.write_all(login_cmd.as_bytes())
        .await
        .map_err(|_| "IMAP login write failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "IMAP login flush failed.".to_owned())?;
    read_imap_tagged(&mut reader, "A001")
        .await
        .map_err(|_| "Mail server rejected the password or username.".to_owned())?;

    wr.write_all(b"A002 LIST \"\" \"*\"\r\n")
        .await
        .map_err(|_| "IMAP LIST failed.".to_owned())?;
    wr.flush()
        .await
        .map_err(|_| "IMAP LIST flush failed.".to_owned())?;
    let list_lines = read_imap_tagged(&mut reader, "A002").await?;

    let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
    let _ = wr.flush().await;

    let mut delimiter = "/".to_owned();
    let mut folders = Vec::new();
    for line in list_lines {
        if let Some((path, delim, well_known)) = parse_imap_list_line(&line) {
            delimiter = delim;
            let name = path.rsplit(&delimiter).next().unwrap_or(&path).to_owned();
            folders.push((path, name, well_known, None));
        }
    }
    if folders.is_empty() {
        folders.push(("INBOX".into(), "Inbox".into(), Some("inbox".into()), None));
    }
    Ok((delimiter, folders))
}

async fn read_smtp_reply_async<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Option<(u16, String)> {
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.len() < 3 {
            return None;
        }
        let code = trimmed[..3].parse::<u16>().ok()?;
        let sep = trimmed.as_bytes().get(3).copied().unwrap_or(b' ');
        if sep != b'-' {
            return Some((code, trimmed[3..].trim_start().to_owned()));
        }
    }
}

async fn smtp_verify(
    host: &str,
    port: u16,
    tls: bool,
    is_loopback: bool,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let stream = connect_mail_stream(host, port, tls, is_loopback).await?;
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = BufReader::new(rd);
    if read_smtp_reply_async(&mut reader)
        .await
        .is_none_or(|(c, _)| c != 220)
    {
        return Err("SMTP server greeting failed.".to_owned());
    }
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
    if gmail_migration_blockers(&db, &account.id) > 0 {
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
        if existing.is_some() && gmail_migration_blockers(&db, &id) > 0 {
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

    let serialized_main = serde_json::to_string(&StoredGrantBlob::from_oauth_grant(
        provider_str(provider),
        "imap",
        &signed.requested_scopes,
        &signed.grant,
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
        delimiter: "/",
        auth_kind: "oauth2",
        mail_transport: if provider == Provider::Google {
            "gmail_api"
        } else {
            "imap"
        },
        display_name: signed.display_name.as_deref(),
        created_at: effective_now_ms(&overrides),
    };
    let default_folders = if existing.is_none() {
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

    let detached_drafts = match upsert_account_and_folders(
        &mut db,
        existing.is_some(),
        &input,
        default_folders.as_deref(),
        provider == Provider::Google,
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
    if !blob.needs_refresh(now) && !blob.access_token.is_empty() {
        return Ok(blob.clone());
    }

    let (client_id, client_secret) = match &configured_google {
        Some(cfg) => (cfg.client_id.clone(), Some(cfg.client_secret.clone())),
        None => (MICROSOFT_CLIENT_ID.to_owned(), None),
    };
    let oauth_grant = blob.to_oauth_grant();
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
        .map_err(|e| fail_redacted(&e, "Could not refresh OAuth access token."))?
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
                .map_err(|_| fail("oauth", "OAuth token refresh failed."))?;
            let st = resp.status().as_u16();
            let txt = read_bounded_text(resp, MAX_HTTP_BODY_BYTES)
                .await
                .map_err(|_| fail("oauth", "OAuth token refresh response exceeded size limit."))?;
            Ok::<(u16, String), Value>((st, txt))
        })?;
        let parsed: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
        if !(200..300).contains(&st) {
            return Err(fail(
                "needs_auth",
                "Sign in again to reconnect this mailbox.",
            ));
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
    let Some(current) = account_by_id(db, &account.id) else {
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
        &blob.purpose,
        &blob.requested_scopes,
        &renewed,
    );
    let json_str = serde_json::to_string(&updated).unwrap_or_default();
    host.write_secret(key, &json_str)
        .map_err(|_| fail("keychain", "Could not persist refreshed OAuth grant."))?;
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
    let mut chars = raw.trim().chars().peekable();
    while let Some(ch) = chars.next() {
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
    if is_online() {
        let sync_res = if account.mail_transport == "gmail_api" {
            sync_gmail_folder(host, &mut db, &account, folder_id)
        } else {
            sync_imap_folder(host, &mut db, &account, folder_id, rule_planner)
        };
        match sync_res {
            Err(err_msg) => {
                let safe_err = sanitize_sync_error(&err_msg);
                let mut cached = list_from_cache(&db, account_id, folder_id, limit, offset);
                if cached["total"].as_i64().unwrap_or(0) == 0 {
                    return fail("sync", &safe_err);
                }
                let now = now_ms();
                cached["sync"] = json!({
                    "accountId": account_id,
                    "folderId": folder_id,
                    "state": "error",
                    "lastError": safe_err,
                    "message": safe_err,
                    "updatedAt": now,
                });
                return ok(cached);
            }
            Ok(()) => {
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
    if let Some(sync) = sync_meta {
        result["sync"] = sync;
    }
    ok(result)
}

struct OwnedSyncedRow {
    id: String,
    gid: String,
    uid: i64,
    uid_validity: i64,
    thread_id: String,
    rfc_id: Option<String>,
    subject: String,
    snippet: String,
    from_addr: String,
    bare_from: String,
    to_json: String,
    date_iso: String,
    list_sort_ts: i64,
    unread: bool,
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

fn sync_gmail_folder(
    host: &mut dyn SpokeHost,
    db: &mut rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
) -> Result<(), String> {
    let overrides = TestLoopbackEndpoints::from_env();
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
    let mut blob = blob_opt.ok_or_else(|| "Gmail credentials are unavailable.".to_owned())?;
    let is_loopback = overrides
        .gmail_port
        .or(overrides.api_port)
        .or(overrides.token_port)
        .is_some();
    let session = HttpSession::new(Duration::from_secs(15), Policy::none(), !is_loopback)
        .map_err(|_| "HTTP client error.".to_owned())?;
    blob = ensure_fresh_oauth_token_with_session(
        host,
        db,
        account,
        &key,
        &blob,
        &overrides,
        Some(&session),
    )
    .map_err(|_| "Gmail token refresh failed.".to_owned())?;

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
        let resolved = session.block_on(async {
            let client = session.client();
            let resp = client
                .get(&labels_url)
                .bearer_auth(&blob.access_token)
                .send()
                .await
                .map_err(|_| "Gmail label lookup failed.".to_owned())?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Gmail label lookup failed (HTTP {}).",
                    resp.status().as_u16()
                ));
            }
            let txt = read_bounded_text(resp, MAX_HTTP_BODY_BYTES)
                .await
                .map_err(|_| "Gmail label list exceeded size limit.".to_owned())?;
            let labels_json = serde_json::from_str::<Value>(&txt)
                .map_err(|_| "Gmail returned invalid label list JSON.".to_owned())?;
            let arr = labels_json["labels"]
                .as_array()
                .ok_or_else(|| "Gmail label list was missing.".to_owned())?;
            let exact: Vec<String> = arr
                .iter()
                .filter(|item| item["name"].as_str() == Some(folder_id))
                .filter_map(|item| item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()))
                .map(str::to_owned)
                .collect();
            if exact.len() == 1 {
                return Ok(exact.into_iter().next().unwrap());
            }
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
                return Ok(ci.into_iter().next().unwrap());
            }
            Err("This cached folder is not available from Gmail. Refresh the folder list; cached mail was retained.".to_owned())
        })?;
        resolved_from_labels = true;
        resolved
    } else {
        return Err("This cached folder is not available from Gmail. Refresh the folder list; cached mail was retained.".to_owned());
    };
    if resolved_from_labels {
        set_folder_provider_id(db, &account.id, folder_id, &label_id);
    }

    let list_url = {
        let mut url = Url::parse(&format!("{base}/messages"))
            .map_err(|_| "Invalid Gmail sync URL.".to_owned())?;
        let mut qp = url.query_pairs_mut();
        if !is_all_mail {
            qp.append_pair("labelIds", &label_id);
        }
        qp.append_pair("maxResults", "25");
        drop(qp);
        url.to_string()
    };
    let (listed_gids, has_next_page, details): (HashSet<String>, bool, Vec<(String, Value)>) =
        session.block_on(async {
            let client = session.client();
            let resp = client
                .get(&list_url)
                .bearer_auth(&blob.access_token)
                .send()
                .await
                .map_err(|_| "Gmail network sync failed.".to_owned())?;
            if !resp.status().is_success() {
                return Err(format!(
                    "Gmail sync failed (HTTP {}).",
                    resp.status().as_u16()
                ));
            }
            let txt = read_bounded_text(resp, MAX_HTTP_BODY_BYTES)
                .await
                .map_err(|_| "Gmail message list response exceeded size limit.".to_owned())?;
            let list_json = serde_json::from_str::<Value>(&txt)
                .map_err(|_| "Gmail returned invalid message list JSON.".to_owned())?;
            let has_next_page = list_json["nextPageToken"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty());
            let msgs = list_json["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut listed_gids = HashSet::with_capacity(msgs.len());
            let mut fetched = Vec::with_capacity(msgs.len());
            for item in msgs {
                let Some(gid) = item["id"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                listed_gids.insert(gid.to_owned());
                let detail_url = format!("{base}/messages/{gid}?format=metadata");
                let Ok(resp) = client
                    .get(&detail_url)
                    .bearer_auth(&blob.access_token)
                    .send()
                    .await
                else {
                    continue;
                };
                if !resp.status().is_success() {
                    continue;
                }
                let Ok(txt) = read_bounded_text(resp, MAX_HTTP_BODY_BYTES).await else {
                    continue;
                };
                if let Ok(detail) = serde_json::from_str::<Value>(&txt) {
                    fetched.push((gid.to_owned(), detail));
                }
            }
            Ok((listed_gids, has_next_page, fetched))
        })?;

    let uid_validity = account.gmail_generation.unwrap_or(1);
    let mut rows: Vec<OwnedSyncedRow> = Vec::with_capacity(details.len());
    let mut excluded_gids: Vec<String> = Vec::new();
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
                labels.iter().any(|l| l == &label_id)
            } else {
                labels.iter().any(|l| l == &label_id) && !has_trash_or_spam
            };
            if !belongs {
                excluded_gids.push(gid);
                continue;
            }
        }
        let headers = detail["payload"]["headers"].as_array();
        let header = |name: &str| -> String {
            headers
                .and_then(|arr| {
                    arr.iter().find(|h| {
                        h["name"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case(name))
                    })
                })
                .and_then(|h| h["value"].as_str())
                .unwrap_or("")
                .to_owned()
        };
        let subject = header("Subject");
        let from_addr = header("From");
        let to_addr = header("To");
        let rfc_id = header("Message-ID");
        let snippet = detail["snippet"].as_str().unwrap_or("").to_owned();
        let thread_id = detail["threadId"].as_str().unwrap_or(&gid).to_owned();
        let ts = detail["internalDate"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or_else(|| effective_now_ms(&overrides));
        let unread = detail_labels
            .as_ref()
            .is_some_and(|arr| arr.iter().any(|l| l == "UNREAD"));
        let bare_from = bare_address(&from_addr);
        let to_json = serde_json::to_string(&if to_addr.is_empty() {
            Vec::<String>::new()
        } else {
            vec![to_addr]
        })
        .unwrap_or_else(|_| "[]".into());
        let date_iso = now_iso_utc(ts);
        let row_id = format!("{}:{gid}", account.id);
        rows.push(OwnedSyncedRow {
            id: row_id,
            gid,
            uid: ts.abs() % 1_000_000_000,
            uid_validity,
            thread_id,
            rfc_id: (!rfc_id.is_empty()).then_some(rfc_id),
            subject,
            snippet,
            from_addr,
            bare_from,
            to_json,
            date_iso,
            list_sort_ts: ts,
            unread,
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
            subject: &row.subject,
            snippet: &row.snippet,
            from_addr: &row.from_addr,
            from_address: &row.bare_from,
            from_display_name: "",
            to_json: &row.to_json,
            date_iso: &row.date_iso,
            list_sort_ts: row.list_sort_ts,
            unread: row.unread,
            text_body: Some(&row.snippet),
            gmail_id: Some(&row.gid),
        })
        .collect();

    reconcile_gmail_folder_sync(
        db,
        &account.id,
        folder_id,
        &label_id,
        is_all_mail,
        !has_next_page,
        &listed_gids,
        &excluded_gids,
        &label_updates,
        &batch,
    )
    .map_err(|_| "Could not persist synced messages.".to_owned())?;
    Ok(())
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
) -> Result<(String, bool), String> {
    if has_imap_control_chars(&account.username) {
        return Err("Credentials contain unsupported control characters.".to_owned());
    }
    if account.auth_kind == "oauth2" {
        let cfg = load_google_client(host.profile_dir());
        let cid = cfg.as_ref().map(|c| c.client_id.as_str());
        let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
        let mut blob =
            blob_opt.ok_or_else(|| "Mailbox OAuth credentials unavailable.".to_owned())?;
        blob = ensure_fresh_oauth_token(host, db, account, &key, &blob, overrides)
            .map_err(|_| "OAuth token refresh failed.".to_owned())?;
        if has_imap_control_chars(&blob.access_token) {
            return Err("Credentials contain unsupported control characters.".to_owned());
        }
        let xoauth2 = xoauth2_sasl_base64(&account.username, &blob.access_token);
        Ok((
            format!("A001 AUTHENTICATE XOAUTH2 {xoauth2}\r\n"),
            !blob.refresh_token.is_empty(),
        ))
    } else {
        let pw = host
            .read_secret(&account.id)
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Mailbox password unavailable.".to_owned())?;
        if has_imap_control_chars(&pw) {
            return Err("Credentials contain unsupported control characters.".to_owned());
        }
        Ok((
            format!(
                "A001 LOGIN \"{}\" \"{}\"\r\n",
                escape_imap_quoted(&account.username),
                escape_imap_quoted(&pw)
            ),
            false,
        ))
    }
}

fn force_imap_oauth_retry(host: &mut dyn SpokeHost, account: &AccountRecord) -> bool {
    let cfg = load_google_client(host.profile_dir());
    let cid = cfg.as_ref().map(|c| c.client_id.as_str());
    let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
    let Some(mut b) = blob_opt else {
        return false;
    };
    b.expires_at = 1;
    b.expires_at_ms = 1;
    serde_json::to_string(&b)
        .ok()
        .is_some_and(|s| host.write_secret(&key, &s).is_ok())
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
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .map_err(|_| ("auth", "IMAP authentication timed out.".to_owned()))?
            .map_err(|_| {
                (
                    "auth",
                    "IMAP connection closed during authentication.".to_owned(),
                )
            })?;
        if n == 0 {
            return Err(("auth", "IMAP server closed the connection.".to_owned()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
        if trimmed.starts_with("A001 ") {
            if trimmed.starts_with("A001 OK") {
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

async fn read_imap_tagged_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
) -> Result<(bool, String, Vec<String>), String> {
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    let prefix = format!("{tag} ");
    for _ in 0..2048 {
        let mut buf = Vec::new();
        let n = tokio::time::timeout(Duration::from_secs(10), reader.read_until(b'\n', &mut buf))
            .await
            .map_err(|_| "IMAP server timed out.".to_owned())?
            .map_err(|_| "IMAP connection closed unexpectedly.".to_owned())?;
        if n == 0 {
            return Err("IMAP server closed the connection.".to_owned());
        }
        total_bytes = total_bytes.saturating_add(n);
        if total_bytes > MAX_IMAP_RESPONSE_BYTES {
            return Err("IMAP response exceeded size limit.".to_owned());
        }
        let trimmed = String::from_utf8_lossy(&buf)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if trimmed.starts_with(&prefix) {
            let ok = trimmed.starts_with(&format!("{tag} OK"));
            return Ok((ok, trimmed, lines));
        }
        lines.push(trimmed);
    }
    Err("IMAP response exceeded line limit.".to_owned())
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

fn parse_imap_search_uids(lines: &[String]) -> Vec<i64> {
    let mut out = Vec::new();
    for line in lines {
        if let Some(rest) = line.strip_prefix("* SEARCH") {
            for tok in rest.split_whitespace() {
                if let Ok(uid) = tok.parse::<i64>() {
                    if uid > 0 {
                        out.push(uid);
                    }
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
    header_bytes: Vec<u8>,
    body_bytes: Vec<u8>,
    full_bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
enum FetchLiteralKind {
    Header,
    Text,
    Full,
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

fn parse_fetch_literal_header(line: &str) -> Option<(usize, FetchLiteralKind)> {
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
    let upper_prefix = line[..open].to_ascii_uppercase();
    let kind = if upper_prefix.contains("BODY[HEADER") {
        FetchLiteralKind::Header
    } else if upper_prefix.contains("BODY[TEXT") {
        FetchLiteralKind::Text
    } else if upper_prefix.contains("BODY[]") || upper_prefix.contains("RFC822") {
        FetchLiteralKind::Full
    } else {
        FetchLiteralKind::Other
    };
    Some((len, kind))
}

async fn read_imap_fetch_items<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
) -> Result<(bool, Vec<ImapFetchedRaw>), String> {
    let tag_prefix = format!("{tag} ");
    let mut items = Vec::new();
    let mut current: Option<ImapFetchedRaw> = None;
    let mut total_bytes = 0usize;

    for _ in 0..8192 {
        let mut line_buf = Vec::new();
        let n = tokio::time::timeout(
            Duration::from_secs(10),
            reader.read_until(b'\n', &mut line_buf),
        )
        .await
        .map_err(|_| "IMAP server timed out reading messages.".to_owned())?
        .map_err(|_| "IMAP connection dropped while reading messages.".to_owned())?;
        if n == 0 {
            return Err("IMAP server closed the connection during FETCH.".to_owned());
        }
        total_bytes = total_bytes.saturating_add(n);
        if total_bytes > MAX_IMAP_RESPONSE_BYTES {
            return Err("IMAP sync response exceeded size limit.".to_owned());
        }
        let line = String::from_utf8_lossy(&line_buf);
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.starts_with(&tag_prefix) {
            if let Some(prev) = current.take() {
                if prev.uid > 0 {
                    items.push(prev);
                }
            }
            let ok = trimmed.starts_with(&format!("{tag} OK"));
            return Ok((ok, items));
        }
        let upper = trimmed.to_ascii_uppercase();
        if trimmed.starts_with("* ") && upper.contains(" FETCH ") {
            if let Some(prev) = current.take() {
                if prev.uid > 0 {
                    items.push(prev);
                }
            }
            current = Some(ImapFetchedRaw::default());
        }
        if let Some(ref mut msg) = current {
            if msg.uid == 0 {
                if let Some(uid) = parse_fetch_uid(trimmed) {
                    msg.uid = uid;
                }
            }
            if msg.flags.is_empty() {
                if let Some(flags) = parse_fetch_flags(trimmed) {
                    msg.flags = flags;
                }
            }
            if msg.internal_date_ms.is_none() {
                msg.internal_date_ms = parse_fetch_internaldate(trimmed);
            }
            if let Some((lit_len, kind)) = parse_fetch_literal_header(trimmed) {
                if total_bytes.saturating_add(lit_len) > MAX_IMAP_RESPONSE_BYTES {
                    return Err("IMAP sync response exceeded size limit.".to_owned());
                }
                let mut raw = vec![0u8; lit_len];
                tokio::time::timeout(Duration::from_secs(15), reader.read_exact(&mut raw))
                    .await
                    .map_err(|_| "IMAP message download timed out.".to_owned())?
                    .map_err(|_| "IMAP message download was truncated.".to_owned())?;
                total_bytes = total_bytes.saturating_add(lit_len);
                match kind {
                    FetchLiteralKind::Header => msg.header_bytes = raw,
                    FetchLiteralKind::Text => msg.body_bytes = raw,
                    FetchLiteralKind::Full => msg.full_bytes = raw,
                    FetchLiteralKind::Other => {}
                }
            }
        }
    }
    Err("IMAP FETCH response exceeded line limit.".to_owned())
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
    let trimmed = tok.trim();
    if trimmed.len() == 5 && (trimmed.starts_with('+') || trimmed.starts_with('-')) {
        if let (Ok(hh), Ok(mm)) = (trimmed[1..3].parse::<i64>(), trimmed[3..5].parse::<i64>()) {
            let sign = if trimmed.starts_with('-') { -1 } else { 1 };
            return sign * (hh * 3600 + mm * 60);
        }
    }
    match trimmed.to_ascii_uppercase().as_str() {
        "EST" => -5 * 3600,
        "EDT" => -4 * 3600,
        "CST" => -6 * 3600,
        "CDT" => -5 * 3600,
        "MST" => -7 * 3600,
        "MDT" => -6 * 3600,
        "PST" => -8 * 3600,
        "PDT" => -7 * 3600,
        _ => 0,
    }
}

fn parse_rfc2822_or_imap_date_ms(raw: &str) -> Option<i64> {
    let after_comma = raw.split_once(',').map_or(raw, |(_, rhs)| rhs).trim();
    let normalized = after_comma.replace('-', " ");
    let parts: Vec<&str> = normalized.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day = parts[0].parse::<i64>().ok()?;
    let month = month_num(parts[1])?;
    let mut year = parts[2].parse::<i64>().ok()?;
    if parts[2].len() == 2 {
        year += if year >= 70 { 1900 } else { 2000 };
    }
    let hms: Vec<&str> = parts[3].split(':').collect();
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
    let tz_secs = parts.get(4).map_or(0, |tok| parse_tz_offset_secs(tok));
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

fn decode_rfc2047_word(token: &str) -> Option<String> {
    let inner = token.strip_prefix("=?")?.strip_suffix("?=")?;
    let (charset_and_enc, encoded) = inner.rsplit_once('?')?;
    let (_, enc) = charset_and_enc.split_once('?')?;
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
    Some(String::from_utf8_lossy(&bytes).into_owned())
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

fn decode_body_bytes(bytes: &[u8], cte: &str) -> String {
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
    String::from_utf8_lossy(&decoded).into_owned()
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

fn extract_imap_text_body(headers: &[(String, String)], raw_body: &[u8]) -> String {
    if raw_body.is_empty() {
        return String::new();
    }
    let header_get = |name: &str| -> &str {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v.as_str())
    };
    let ct = header_get("content-type");
    let cte = header_get("content-transfer-encoding");
    let ct_lower = ct.to_ascii_lowercase();
    if ct_lower.contains("multipart/") {
        if let Some(boundary) = extract_header_param(ct, "boundary") {
            let marker = format!("--{boundary}");
            let body_lossy = String::from_utf8_lossy(raw_body);
            let mut html_fallback = String::new();
            for part in body_lossy.split(&marker).skip(1) {
                if part.starts_with("--") {
                    break;
                }
                let trimmed_part = part.trim_start_matches(['\r', '\n']);
                let (p_hdr_bytes, p_body_bytes) = split_raw_rfc822(trimmed_part.as_bytes());
                let p_headers = parse_rfc5322_headers(p_hdr_bytes);
                let p_ct = p_headers
                    .iter()
                    .find(|(k, _)| k == "content-type")
                    .map_or("text/plain", |(_, v)| v.as_str())
                    .to_ascii_lowercase();
                let p_cte = p_headers
                    .iter()
                    .find(|(k, _)| k == "content-transfer-encoding")
                    .map_or("", |(_, v)| v.as_str());
                if p_ct.contains("text/plain") {
                    return decode_body_bytes(p_body_bytes, p_cte)
                        .chars()
                        .take(MAX_IMAP_BODY_SNIPPET_BYTES)
                        .collect();
                }
                if p_ct.contains("text/html") && html_fallback.is_empty() {
                    html_fallback = strip_html_tags(&decode_body_bytes(p_body_bytes, p_cte));
                }
            }
            if !html_fallback.is_empty() {
                return html_fallback;
            }
        }
    }
    let decoded = decode_body_bytes(raw_body, cte);
    let text = if ct_lower.contains("text/html") {
        strip_html_tags(&decoded)
    } else {
        decoded
    };
    text.chars().take(MAX_IMAP_BODY_SNIPPET_BYTES).collect()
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
    subject: String,
    snippet: String,
    from_addr: String,
    bare_from: String,
    from_display_name: String,
    to_json: String,
    date_iso: String,
    list_sort_ts: i64,
    unread: bool,
    text_body: String,
}

fn convert_imap_fetched_row(
    account_id: &str,
    folder_id: &str,
    uid_validity: i64,
    now_fallback_ms: i64,
    raw: ImapFetchedRaw,
) -> OwnedImapRow {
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

    let subject = decode_header_value(header_get("subject"));
    let from_addr = decode_header_value(header_get("from"));
    let bare_from = bare_address(&from_addr);
    let from_display_name = extract_display_name(&from_addr);
    let to_list = split_recipients(header_get("to"));
    let to_json = serde_json::to_string(&to_list).unwrap_or_else(|_| "[]".into());
    let rfc_raw = header_get("message-id").trim();
    let rfc_id = (!rfc_raw.is_empty()).then(|| rfc_raw.to_owned());
    let refs_first = header_get("references")
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty());
    let in_reply = header_get("in-reply-to").trim();
    let thread_id = refs_first
        .or((!in_reply.is_empty()).then_some(in_reply))
        .or(rfc_id.as_deref())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{account_id}:imap:{folder_id}:{}", raw.uid));
    let ts = parse_rfc2822_or_imap_date_ms(header_get("date"))
        .or(raw.internal_date_ms)
        .unwrap_or(now_fallback_ms);
    let date_iso = now_iso_utc(ts);
    let unread = !raw.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen"));
    let text_body = extract_imap_text_body(&headers, body_bytes);
    let snippet = make_snippet(&text_body);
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
        subject,
        snippet,
        from_addr,
        bare_from,
        from_display_name,
        to_json,
        date_iso,
        list_sort_ts: ts,
        unread,
        text_body,
    }
}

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
    let tx = db
        .transaction()
        .map_err(|_| "Could not start IMAP sync transaction.".to_owned())?;

    if table_exists(&tx, "messages") {
        let mcols = table_columns(&tx, "messages");
        let has_pending = mcols.contains("draft_pending");
        let has_is_draft = mcols.contains("is_draft");
        let not_pending = match (has_pending, has_is_draft) {
            (true, true) => "COALESCE(draft_pending, 0) = 0 AND COALESCE(is_draft, 0) = 0",
            (true, false) => "COALESCE(draft_pending, 0) = 0",
            (false, true) => "COALESCE(is_draft, 0) = 0",
            (false, false) => "1 = 1",
        };

        if prev_uv > 0 && eff_uv > 0 && prev_uv != eff_uv {
            let sql = format!(
                "DELETE FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending} AND uid > 0"
            );
            let _ = tx.execute(&sql, params![account_id, folder_id]);
        } else if exists_count == 0 {
            let sql = format!(
                "DELETE FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending} AND uid > 0"
            );
            let _ = tx.execute(&sql, params![account_id, folder_id]);
        } else if search_ok {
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
                    .filter(|(_, uid)| !all_server_uids.contains(uid))
                    .map(|(id, _)| id)
                    .collect();
                collected
            };
            for id in stale_ids {
                let _ = tx.execute("DELETE FROM messages WHERE id = ?1", [id]);
            }
        }

        let extended = mcols.contains("gmail_id") && mcols.contains("body_complete");
        for row in rows {
            let existing_id: Option<String> = tx
                .query_row(
                    &format!(
                        "SELECT id FROM messages
                         WHERE account_id = ?1 AND folder_path = ?2 AND uid = ?3 AND uid_validity = ?4 AND {not_pending}
                         ORDER BY rowid ASC LIMIT 1"
                    ),
                    params![account_id, folder_id, row.uid, row.uid_validity],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();

            if let Some(kept_id) = existing_id {
                if extended {
                    tx.execute(
                        "UPDATE messages
                         SET thread_id = ?1,
                             rfc_message_id = COALESCE(?2, rfc_message_id),
                             subject = ?3,
                             snippet = CASE WHEN ?4 != '' THEN ?4 ELSE snippet END,
                             from_addr = ?5,
                             from_address = ?6,
                             from_display_name = ?7,
                             to_json = ?8,
                             date_iso = ?9,
                             list_sort_ts = ?10,
                             unread = ?11,
                             text_body = COALESCE(NULLIF(text_body, ''), ?12)
                         WHERE id = ?13",
                        params![
                            row.thread_id,
                            row.rfc_id,
                            row.subject,
                            row.snippet,
                            row.from_addr,
                            row.bare_from,
                            row.from_display_name,
                            row.to_json,
                            row.date_iso,
                            row.list_sort_ts,
                            i64::from(row.unread),
                            row.text_body,
                            kept_id,
                        ],
                    )
                    .map_err(|_| "Could not update synced IMAP message.".to_owned())?;
                } else {
                    tx.execute(
                        "UPDATE messages
                         SET thread_id = ?1,
                             rfc_message_id = COALESCE(?2, rfc_message_id),
                             subject = ?3,
                             snippet = CASE WHEN ?4 != '' THEN ?4 ELSE snippet END,
                             from_addr = ?5,
                             to_json = ?6,
                             date_iso = ?7,
                             list_sort_ts = ?8,
                             unread = ?9,
                             text_body = COALESCE(NULLIF(text_body, ''), ?10)
                         WHERE id = ?11",
                        params![
                            row.thread_id,
                            row.rfc_id,
                            row.subject,
                            row.snippet,
                            row.from_addr,
                            row.to_json,
                            row.date_iso,
                            row.list_sort_ts,
                            i64::from(row.unread),
                            row.text_body,
                            kept_id,
                        ],
                    )
                    .map_err(|_| "Could not update synced IMAP message.".to_owned())?;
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
                if extended {
                    tx.execute(
                        "INSERT OR REPLACE INTO messages (
                            id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id,
                            subject, snippet, from_addr, from_address, from_display_name, to_json,
                            date_iso, list_sort_ts, unread, text_body, body_complete, gmail_id
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, 1, NULL)",
                        params![
                            chosen_id,
                            account_id,
                            folder_id,
                            row.uid,
                            row.uid_validity,
                            row.thread_id,
                            row.rfc_id,
                            row.subject,
                            row.snippet,
                            row.from_addr,
                            row.bare_from,
                            row.from_display_name,
                            row.to_json,
                            row.date_iso,
                            row.list_sort_ts,
                            i64::from(row.unread),
                            row.text_body,
                        ],
                    )
                    .map_err(|_| "Could not persist synced IMAP message.".to_owned())?;
                } else {
                    tx.execute(
                        "INSERT OR REPLACE INTO messages (
                            id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id,
                            subject, snippet, from_addr, to_json, date_iso, list_sort_ts, unread, text_body
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                        params![
                            chosen_id,
                            account_id,
                            folder_id,
                            row.uid,
                            row.uid_validity,
                            row.thread_id,
                            row.rfc_id,
                            row.subject,
                            row.snippet,
                            row.from_addr,
                            row.to_json,
                            row.date_iso,
                            row.list_sort_ts,
                            i64::from(row.unread),
                            row.text_body,
                        ],
                    )
                    .map_err(|_| "Could not persist synced IMAP message.".to_owned())?;
                }
            }
        }

        if table_exists(&tx, "folders") {
            let fcols = table_columns(&tx, "folders");
            let count_sql = format!(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN unread != 0 THEN 1 ELSE 0 END), 0)
                 FROM messages WHERE account_id = ?1 AND folder_path = ?2 AND {not_pending}"
            );
            let (db_total, db_unread) = tx
                .query_row(&count_sql, params![account_id, folder_id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })
                .unwrap_or((0, 0));
            let complete_sync = !search_ok || all_server_uids.len() <= MAX_IMAP_SYNC_MESSAGES;
            let final_total = if exists_count == 0 {
                0
            } else if search_ok && complete_sync {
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
            if fcols.contains("uid_cursor") {
                let max_uid = all_server_uids
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(0)
                    .max(rows.iter().map(|r| r.uid).max().unwrap_or(0));
                if max_uid > 0 {
                    if prev_uv > 0 && eff_uv > 0 && prev_uv != eff_uv {
                        sets.push(format!("uid_cursor = {max_uid}"));
                    } else {
                        sets.push(format!(
                            "uid_cursor = MAX(COALESCE(uid_cursor, 0), {max_uid})"
                        ));
                    }
                }
            }
            if !sets.is_empty() {
                let update_sql = format!(
                    "UPDATE folders SET {} WHERE account_id = ?1 AND path = ?2",
                    sets.join(", ")
                );
                let _ = tx.execute(&update_sql, params![account_id, folder_id]);
            }
        }
    }

    tx.commit()
        .map_err(|_| "Could not commit IMAP sync transaction.".to_owned())?;
    Ok(())
}

fn sync_imap_folder(
    host: &mut dyn SpokeHost,
    db: &mut rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
    rule_planner: Option<ImapRulePlanner>,
) -> Result<(), String> {
    if folder_id.trim().is_empty() || has_imap_control_chars(folder_id) {
        return Err("Invalid IMAP folder path.".to_owned());
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let prev_uv = folders_for(db, &account.id)
        .into_iter()
        .find(|f| f.path == folder_id)
        .map_or(0, |f| f.uid_validity);
    let mut retry = ImapLoginRetry::default();

    loop {
        let (auth_cmd, can_renew) = imap_auth_command(host, db, account, &overrides)?;
        let rt = tokio_rt().map_err(|_| "Runtime error.".to_owned())?;
        let res = rt.block_on(async {
            let stream =
                connect_mail_stream(&account.imap_host, port, account.imap_tls, is_loopback)
                    .await
                    .map_err(|e| ("connect", e))?;
            let (rd, mut wr) = tokio::io::split(stream);
            let mut reader = BufReader::new(rd);
            let mut greeting = String::new();
            tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut greeting))
                .await
                .map_err(|_| ("greet", "IMAP greeting timed out.".to_owned()))?
                .map_err(|_| ("greet", "IMAP greeting failed.".to_owned()))?;
            if !greeting.starts_with("* OK") {
                return Err(("greet", "IMAP greeting failed.".to_owned()));
            }
            authenticate_imap_session(&mut reader, &mut wr, &auth_cmd).await?;

            let select_cmd = format!(
                "A002 SELECT \"{}\"\r\n",
                escape_imap_quoted(folder_id)
            );
            wr.write_all(select_cmd.as_bytes())
                .await
                .map_err(|_| ("sync", "IMAP SELECT failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("sync", "IMAP SELECT failed.".to_owned()))?;
            let (select_ok, _, select_lines) = read_imap_tagged_bounded(&mut reader, "A002")
                .await
                .map_err(|e| ("sync", e))?;
            if !select_ok {
                return Err(("sync", "IMAP SELECT rejected the folder.".to_owned()));
            }

            let exists_count: i64 = select_lines
                .iter()
                .find_map(|l| {
                    let rest = l.strip_prefix("* ")?;
                    rest.strip_suffix(" EXISTS")?.trim().parse::<i64>().ok()
                })
                .unwrap_or(0);
            let server_uv = extract_imap_uidvalidity(&select_lines).unwrap_or(0);

            let mut search_ok = false;
            let mut all_uids = Vec::new();
            let mut fetched = Vec::new();
            if exists_count > 0 {
                wr.write_all(b"A003 UID SEARCH ALL\r\n")
                    .await
                    .map_err(|_| ("sync", "IMAP UID SEARCH failed.".to_owned()))?;
                wr.flush()
                    .await
                    .map_err(|_| ("sync", "IMAP UID SEARCH failed.".to_owned()))?;
                let (s_ok, _, search_lines) = read_imap_tagged_bounded(&mut reader, "A003")
                    .await
                    .map_err(|e| ("sync", e))?;
                if s_ok {
                    search_ok = true;
                    all_uids = parse_imap_search_uids(&search_lines);
                }

                let start_idx = all_uids.len().saturating_sub(MAX_IMAP_SYNC_MESSAGES);
                let target_uids = &all_uids[start_idx..];
                if !target_uids.is_empty() {
                    let uid_set = target_uids
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let fetch_cmd = format!(
                        "A004 UID FETCH {uid_set} (UID FLAGS INTERNALDATE BODY.PEEK[HEADER] BODY.PEEK[TEXT]<0.{MAX_IMAP_BODY_SNIPPET_BYTES}>)\r\n"
                    );
                    wr.write_all(fetch_cmd.as_bytes())
                        .await
                        .map_err(|_| ("sync", "IMAP UID FETCH failed.".to_owned()))?;
                    wr.flush()
                        .await
                        .map_err(|_| ("sync", "IMAP UID FETCH failed.".to_owned()))?;
                    let (fetch_ok, items) = read_imap_fetch_items(&mut reader, "A004")
                        .await
                        .map_err(|e| ("sync", e))?;
                    if fetch_ok {
                        fetched = items;
                    } else {
                        let fallback_cmd =
                            format!("A005 UID FETCH {uid_set} (UID FLAGS BODY.PEEK[])\r\n");
                        wr.write_all(fallback_cmd.as_bytes())
                            .await
                            .map_err(|_| ("sync", "IMAP UID FETCH failed.".to_owned()))?;
                        wr.flush()
                            .await
                            .map_err(|_| ("sync", "IMAP UID FETCH failed.".to_owned()))?;
                        let (fb_ok, fb_items) = read_imap_fetch_items(&mut reader, "A005")
                            .await
                            .map_err(|e| ("sync", e))?;
                        if fb_ok {
                            fetched = fb_items;
                        }
                    }
                    let _ = wr.write_all(b"A006 LOGOUT\r\n").await;
                } else {
                    let _ = wr.write_all(b"A004 LOGOUT\r\n").await;
                }
            } else {
                let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
            }
            let _ = wr.flush().await;
            Ok((exists_count, server_uv, search_ok, all_uids, fetched))
        });

        match res {
            Ok((exists_count, server_uv, search_ok, all_uids, fetched)) => {
                let eff_uv = if server_uv > 0 {
                    server_uv
                } else if prev_uv > 0 {
                    prev_uv
                } else {
                    1
                };
                let now = effective_now_ms(&overrides);
                let rows: Vec<OwnedImapRow> = fetched
                    .into_iter()
                    .map(|raw| convert_imap_fetched_row(&account.id, folder_id, eff_uv, now, raw))
                    .collect();
                let all_set: HashSet<i64> = all_uids.into_iter().collect();
                reconcile_imap_folder_sync(
                    db,
                    &account.id,
                    folder_id,
                    exists_count,
                    eff_uv,
                    prev_uv,
                    search_ok,
                    &all_set,
                    &rows,
                    now,
                )?;
                if let Some(planner) = rule_planner {
                    execute_imap_on_sync_rules(
                        host, db, account, folder_id, eff_uv, &all_set, &rows, planner,
                    );
                }
                return Ok(());
            }
            Err(("auth", msg)) if retry.on_login_rejected(can_renew) => {
                if !force_imap_oauth_retry(host, account) {
                    return Err(msg);
                }
            }
            Err((_, msg)) => return Err(msg),
        }
    }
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
) -> Result<(String, bool), String> {
    let db = open_mail_db(host.profile_dir())
        .map_err(|_| "Mailbox database is unavailable.".to_owned())?;
    imap_auth_command(host, &db, account, overrides)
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
        let (auth_cmd, can_renew) = imap_auth_command_from_host(host, account, &overrides)?;
        let rt = tokio_rt().map_err(|_| "Runtime error.".to_owned())?;
        let res = rt.block_on(async {
            let stream =
                connect_mail_stream(&account.imap_host, port, account.imap_tls, is_loopback)
                    .await
                    .map_err(|e| ("connect", e))?;
            let (rd, mut wr) = tokio::io::split(stream);
            let mut reader = BufReader::new(rd);
            let mut greeting = String::new();
            tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut greeting))
                .await
                .map_err(|_| ("greet", "IMAP greeting timed out.".to_owned()))?
                .map_err(|_| ("greet", "IMAP greeting failed.".to_owned()))?;
            if !greeting.starts_with("* OK") {
                return Err(("greet", "IMAP greeting failed.".to_owned()));
            }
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
                if !force_imap_oauth_retry(host, account) {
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
        let (auth_cmd, can_renew) = imap_auth_command_from_host(host, account, &overrides)?;
        let rt = tokio_rt().map_err(|_| "Runtime error.".to_owned())?;
        let res = rt.block_on(async {
            let stream =
                connect_mail_stream(&account.imap_host, port, account.imap_tls, is_loopback)
                    .await
                    .map_err(|e| ("connect", e))?;
            let (rd, mut wr) = tokio::io::split(stream);
            let mut reader = BufReader::new(rd);
            let mut greeting = String::new();
            tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut greeting))
                .await
                .map_err(|_| ("greet", "IMAP greeting timed out.".to_owned()))?
                .map_err(|_| ("greet", "IMAP greeting failed.".to_owned()))?;
            if !greeting.starts_with("* OK") {
                return Err(("greet", "IMAP greeting failed.".to_owned()));
            }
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
                if !force_imap_oauth_retry(host, account) {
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

fn parse_recipient_list(val: &Value) -> Vec<String> {
    let items: Vec<&Value> = match val {
        Value::Array(arr) => arr.iter().collect(),
        Value::Null => Vec::new(),
        other => vec![other],
    };
    let mut out = Vec::new();
    for item in items {
        let candidate = if let Some(s) = item.as_str() {
            s.trim().to_owned()
        } else if let Some(obj) = item.as_object() {
            let addr = obj
                .get("address")
                .or_else(|| obj.get("email"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if addr.is_empty() {
                String::new()
            } else {
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if name.is_empty() {
                    addr.to_owned()
                } else {
                    format!("{name} <{addr}>")
                }
            }
        } else {
            String::new()
        };
        if !candidate.is_empty() && !candidate.contains(['\r', '\n']) {
            out.push(candidate);
        }
    }
    out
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

    let to_list = parse_recipient_list(&payload["to"]);
    let cc_list = parse_recipient_list(&payload["cc"]);
    let bcc_list = parse_recipient_list(&payload["bcc"]);
    if to_list.is_empty() && cc_list.is_empty() && bcc_list.is_empty() {
        return fail("invalid", "Add a recipient.");
    }

    let subject = payload["subject"].as_str().unwrap_or("").trim();
    if subject.contains(['\r', '\n']) {
        return fail("invalid", "Subject cannot contain line breaks.");
    }
    let html_body = payload["body"].as_str().unwrap_or("");
    let text_body = payload["text"].as_str().unwrap_or(html_body);

    let domain = from_addr.split('@').nth(1).unwrap_or("morrow.local");
    let message_id = format!("<{}.{domain}>", random_hex(12));
    let from_header = if from_name.is_empty() {
        from_addr.clone()
    } else {
        format!("\"{}\" <{from_addr}>", from_name.replace('"', "\\\""))
    };

    let mut rfc_lines = vec![
        format!("From: {from_header}"),
        format!("Message-ID: {message_id}"),
        format!("Subject: {subject}"),
        "MIME-Version: 1.0".to_owned(),
    ];
    if !to_list.is_empty() {
        rfc_lines.push(format!("To: {}", to_list.join(", ")));
    }
    if !cc_list.is_empty() {
        rfc_lines.push(format!("Cc: {}", cc_list.join(", ")));
    }
    if let Some(in_reply) = payload["inReplyTo"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
    {
        rfc_lines.push(format!("In-Reply-To: {in_reply}"));
    }
    if let Some(refs) = payload["references"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
    {
        rfc_lines.push(format!("References: {refs}"));
    }
    rfc_lines.push("Content-Type: text/html; charset=utf-8".to_owned());
    rfc_lines.push(String::new());
    rfc_lines.push(html_body.to_owned());
    let raw_rfc5322 = rfc_lines.join("\r\n");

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
        for addr in to_list.iter().chain(cc_list.iter()).chain(bcc_list.iter()) {
            let bare = bare_address(addr);
            if !bare.is_empty() {
                rcpts.push(bare);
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
                    to_list: &to_list,
                    subject,
                    html_body,
                    text_body,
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
        let stream = match connect_mail_stream(
            &account.smtp_host,
            port,
            account.smtp_tls,
            is_loopback,
        )
        .await
        {
            Ok(s) => s,
            Err(msg) => return SendOutcome::FailedPreSend { message: msg },
        };
        let (rd, mut wr) = tokio::io::split(stream);
        let mut reader = BufReader::new(rd);

        if read_smtp_reply_async(&mut reader)
            .await
            .is_none_or(|(c, _)| c != 220)
        {
            return SendOutcome::FailedPreSend {
                message: "SMTP server greeting failed.".to_owned(),
            };
        }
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
    let accounts = match open_mail_db(host.profile_dir()) {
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
    let Some(email_id) = payload
        .get("emailId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let db = open_mail_db(host.profile_dir())?;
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
    let Some(account_id) = msg_acc else {
        return Ok(None);
    };
    if payload
        .get("accountId")
        .and_then(Value::as_str)
        .is_some_and(|hint| hint != account_id)
    {
        return Ok(None);
    }
    let Some(account) = account_by_id(&db, &account_id) else {
        return Ok(None);
    };
    if account.provider() != "google" || account.auth_kind != "oauth2" {
        return Ok(None);
    }

    let overrides = TestLoopbackEndpoints::from_env();
    let configured_google = load_google_client(host.profile_dir());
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
        let mut found: Option<(String, StoredGrantBlob, String)> = None;
        for candidate in [
            format!("{}:organize", account.id),
            format!("{}:bundle", account.id),
            account.id.clone(),
        ] {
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
        let (auth_cmd, can_renew) = match imap_auth_command_from_host(host, &account, &overrides) {
            Ok(v) => v,
            Err(msg) => {
                return ImapMoveOutcome::NotMoved {
                    code: "auth",
                    message: msg,
                };
            }
        };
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
            let stream = match connect_mail_stream(&account.imap_host, port, account.imap_tls, is_loopback).await {
                Ok(s) => s,
                Err(msg) => {
                    return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                        code: "PROVIDER_ERROR",
                        message: msg,
                    });
                }
            };
            let (rd, mut wr) = tokio::io::split(stream);
            let mut reader = BufReader::new(rd);
            let mut greeting = String::new();
            if tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut greeting))
                .await
                .is_err()
                || !greeting.starts_with("* OK")
            {
                return StepOutcome::Done(ImapMoveOutcome::NotMoved {
                    code: "PROVIDER_ERROR",
                    message: "IMAP greeting failed.".to_owned(),
                });
            }
            let mut caps = extract_imap_capabilities(&[greeting]);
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
                if !force_imap_oauth_retry(host, &account) {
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
struct PlannedRuleStep {
    uid: i64,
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
    let folders = folders_for(db, &account.id);
    let is_inbox = folder_id.eq_ignore_ascii_case("INBOX")
        || folders
            .iter()
            .any(|f| f.path == folder_id && f.well_known.as_deref() == Some("inbox"));
    if !is_inbox || !table_exists(db, "inbox_rules") || !table_exists(db, "messages") {
        return;
    }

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
    let mut min_since_uid: Option<i64> = None;
    {
        let Ok(mut stmt) = db.prepare(
            "SELECT id, name, enabled, match_json, actions_json, since_uid, position
             FROM inbox_rules WHERE account_id = ?1 ORDER BY position ASC, id ASC",
        ) else {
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
            ))
        }) else {
            return;
        };
        for (id, name, enabled, match_raw, actions_raw, since_uid, position) in rule_rows.flatten()
        {
            if enabled != 0 {
                min_since_uid = Some(min_since_uid.map_or(since_uid, |cur| cur.min(since_uid)));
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
         WHERE account_id = ?1 AND folder_path = ?2 AND uid > ?3 AND {not_pending}
         ORDER BY uid ASC"
    );
    let mut msg_vals = Vec::new();
    if let Ok(mut stmt) = db.prepare(&msg_sql) {
        if let Ok(mapped) = stmt.query_map(params![account.id, folder_id, min_since], |r| {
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
                Some(PlannedRuleStep {
                    uid,
                    mark_read,
                    star,
                    dest_folder,
                })
            })
            .collect()
    };

    if steps.is_empty() {
        if max_inbox_uid > 0 {
            let _ = db.execute(
                "UPDATE inbox_rules SET since_uid = MAX(since_uid, ?1) WHERE account_id = ?2",
                params![max_inbox_uid, account.id],
            );
        }
        return;
    }

    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let mut retry = ImapLoginRetry::default();
    let needs_move = steps.iter().any(|s| s.dest_folder.is_some());

    let (applied, failed_at_uid) = loop {
        let (auth_cmd, can_renew) = match imap_auth_command_from_host(host, account, &overrides) {
            Ok(v) => v,
            Err(msg) => {
                host.diagnostics_note("imap.rules", &msg);
                return;
            }
        };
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
            let stream =
                match connect_mail_stream(&account.imap_host, port, account.imap_tls, is_loopback)
                    .await
                {
                    Ok(s) => s,
                    Err(e) => return BatchOutcome::Abort(e),
                };
            let (rd, mut wr) = tokio::io::split(stream);
            let mut reader = BufReader::new(rd);
            let mut greeting = String::new();
            if tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut greeting))
                .await
                .is_err()
                || !greeting.starts_with("* OK")
            {
                return BatchOutcome::Abort("IMAP greeting failed.".to_owned());
            }
            let mut caps = extract_imap_capabilities(&[greeting]);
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
                if !force_imap_oauth_retry(host, account) {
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
            let final_uid = if new_uid > 0 { new_uid } else { 0 };
            let final_uv = if new_uv > 0 { new_uv } else { eff_uv };
            let _ = tx.execute(
                "UPDATE messages SET folder_path = ?1, uid = ?2, uid_validity = ?3
                 WHERE account_id = ?4 AND folder_path = ?5 AND uid = ?6 AND uid_validity = ?7",
                params![dest, final_uid, final_uv, account.id, folder_id, step.uid, eff_uv],
            );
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

    if safe_max_uid > 0 {
        let _ = tx.execute(
            "UPDATE inbox_rules SET since_uid = MAX(since_uid, ?1) WHERE account_id = ?2",
            params![safe_max_uid, account.id],
        );
    }
    if tx.commit().is_ok() && !applied.is_empty() {
        host.emit_event(
            "mail:emailsUpdated",
            json!({ "accountId": account.id, "folderId": folder_id, "folderIds": touched_folders }),
        );
    }
}

#[allow(dead_code)]
fn _unused_placeholder(_: &HashMap<String, String>) {}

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

    #[test]
    fn list_from_network_reports_sync_error_when_cache_nonempty_and_omits_premature_accounts_updated(
    ) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-w1hf1-err-swallow-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let db = rusqlite::Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER, unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0, synced_at INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             INSERT INTO accounts VALUES ('acct-err','u@example.test','u@example.test','custom','127.0.0.1',1,0,'127.0.0.1',1,0,'/',NULL,1000,'U',NULL,'password','imap',0);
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
}
