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
    cleanup_submitted_draft, fail, fail_redacted, fail_send, fail_with, file_sent_message_locally,
    folders_for, gmail_migration_blockers, list_from_cache, now_iso_utc, now_ms, ok, open_mail_db,
    random_hex, reconcile_gmail_folder_sync, record_unknown_delivery_recovery, set_auth_error,
    set_folder_provider_id, upsert_account_and_folders, validate_outgoing_from, AccountRecord,
    FolderSpec, OutboxJournal, OutboxState, SentMessageLocal, SyncedMessage, UpsertAccountInput,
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
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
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
    if upper_attrs.contains("\\JUNK")
        || name.eq_ignore_ascii_case("Junk")
        || name.eq_ignore_ascii_case("Spam")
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
    let http_session = HttpSession::new(Duration::from_secs(15), Policy::none(), !is_loopback_http)?;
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

pub fn list_from_network(host: &mut dyn SpokeHost, payload: &Value) -> Value {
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

    if is_online() {
        let sync_res = if account.mail_transport == "gmail_api" {
            sync_gmail_folder(host, &mut db, &account, folder_id)
        } else {
            sync_imap_folder(host, &db, &account, folder_id)
        };
        if let Err(err_msg) = sync_res {
            let cached = list_from_cache(&db, account_id, folder_id, limit, offset);
            if cached["total"].as_i64().unwrap_or(0) == 0 {
                return fail("sync", &err_msg);
            }
        }
    }

    let views = account_views(&db);
    host.emit_event(
        "mail:accountsUpdated",
        json!({ "source": "server", "accounts": views }),
    );
    ok(list_from_cache(&db, account_id, folder_id, limit, offset))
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
        f.well_known.as_deref() == Some("all")
            || f.provider_id.as_deref() == Some("__gmail_all__")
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

fn sync_imap_folder(
    host: &mut dyn SpokeHost,
    db: &rusqlite::Connection,
    account: &AccountRecord,
    folder_id: &str,
) -> Result<(), String> {
    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback = overrides.imap_port.is_some() || account.imap_host == "127.0.0.1";
    let port = overrides.imap_port.unwrap_or(account.imap_port);
    let mut retry = ImapLoginRetry::default();

    loop {
        let (auth_cmd, can_renew) = if account.auth_kind == "oauth2" {
            let cfg = load_google_client(host.profile_dir());
            let cid = cfg.as_ref().map(|c| c.client_id.as_str());
            let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
            let mut blob =
                blob_opt.ok_or_else(|| "Mailbox OAuth credentials unavailable.".to_owned())?;
            blob = ensure_fresh_oauth_token(host, db, account, &key, &blob, &overrides)
                .map_err(|_| "OAuth token refresh failed.".to_owned())?;
            let xoauth2 = xoauth2_sasl_base64(&account.username, &blob.access_token);
            (
                format!("A001 AUTHENTICATE XOAUTH2 {xoauth2}\r\n"),
                !blob.refresh_token.is_empty(),
            )
        } else {
            let pw = host
                .read_secret(&account.id)
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Mailbox password unavailable.".to_owned())?;
            (
                format!(
                    "A001 LOGIN \"{}\" \"{}\"\r\n",
                    account.username.replace('"', "\\\""),
                    pw.replace('"', "\\\"")
                ),
                false,
            )
        };

        let rt = tokio_rt().map_err(|_| "Runtime error.".to_owned())?;
        let res = rt.block_on(async {
            let stream =
                connect_mail_stream(&account.imap_host, port, account.imap_tls, is_loopback)
                    .await
                    .map_err(|e| ("connect", e))?;
            let (rd, mut wr) = tokio::io::split(stream);
            let mut reader = BufReader::new(rd);
            let mut greeting = String::new();
            reader
                .read_line(&mut greeting)
                .await
                .map_err(|_| ("greet", "IMAP greeting failed.".to_owned()))?;
            if !greeting.starts_with("* OK") {
                return Err(("greet", "IMAP greeting failed.".to_owned()));
            }
            wr.write_all(auth_cmd.as_bytes())
                .await
                .map_err(|_| ("auth", "IMAP login failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("auth", "IMAP login failed.".to_owned()))?;
            if read_imap_tagged(&mut reader, "A001").await.is_err() {
                return Err(("auth", "IMAP authentication rejected.".to_owned()));
            }
            let select_cmd = format!("A002 SELECT \"{}\"\r\n", folder_id.replace('"', "\\\""));
            wr.write_all(select_cmd.as_bytes())
                .await
                .map_err(|_| ("sync", "IMAP SELECT failed.".to_owned()))?;
            wr.flush()
                .await
                .map_err(|_| ("sync", "IMAP SELECT failed.".to_owned()))?;
            let select_lines = read_imap_tagged(&mut reader, "A002")
                .await
                .map_err(|e| ("sync", e))?;
            let _ = wr.write_all(b"A003 LOGOUT\r\n").await;
            let _ = wr.flush().await;
            Ok(select_lines)
        });

        match res {
            Ok(lines) => {
                let exists_count: i64 = lines
                    .iter()
                    .find_map(|l| {
                        let rest = l.strip_prefix("* ")?;
                        rest.strip_suffix(" EXISTS")?.trim().parse::<i64>().ok()
                    })
                    .unwrap_or(0);
                let _ = db.execute(
                    "UPDATE folders SET total = MAX(total, ?1), synced_at = ?2 WHERE account_id = ?3 AND path = ?4",
                    rusqlite::params![exists_count, effective_now_ms(&overrides), account.id, folder_id],
                );
                return Ok(());
            }
            Err(("auth", msg)) if retry.on_login_rejected(can_renew) => {
                // Force expiry on stored grant so next iteration performs 1 renewal + retry
                let cfg = load_google_client(host.profile_dir());
                let cid = cfg.as_ref().map(|c| c.client_id.as_str());
                let (key, blob_opt) = select_secret_key(host, account, "imap", cid);
                if let Some(mut b) = blob_opt {
                    b.expires_at = 1;
                    b.expires_at_ms = 1;
                    if let Ok(s) = serde_json::to_string(&b) {
                        let _ = host.write_secret(&key, &s);
                    }
                } else {
                    return Err(msg);
                }
            }
            Err((_, msg)) => return Err(msg),
        }
    }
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
    let Ok(session) = HttpSession::new(Duration::from_secs(20), Policy::none(), !is_loopback) else {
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

#[allow(dead_code)]
fn _unused_placeholder(_: &HashMap<String, String>) {}
