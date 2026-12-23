#![forbid(unsafe_code)]

//! SEC-07 Layer 3: Fail-closed provider write confirmations, `MORROWJ1` intent
//! journaling, `Unknown` quarantine, and ManageSieve `STARTTLS` conflict guard.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

pub const DEFAULT_MANAGESIEVE_PORT: u16 = 4190;
pub const MANAGESIEVE_SCRIPT_NAME: &str = "morrow-vacation";
pub const INTENT_JOURNAL_MAGIC: &[u8; 8] = b"MORROWJ1";
pub const MAX_MANAGESIEVE_LITERAL_BYTES: usize = 256 * 1024;
const MAX_MANAGESIEVE_LINE_BYTES: usize = 16 * 1024;
const MAX_MANAGESIEVE_REPLY_LINES: usize = 1024;
const MAX_MANAGESIEVE_REPLY_BYTES: usize = 512 * 1024;
const MAX_SMTP_LINE_BYTES: usize = 8 * 1024;
const MAX_SMTP_REPLY_LINES: usize = 128;
const MAX_SMTP_REPLY_BYTES: usize = 64 * 1024;
const MAX_HTTP_WRITE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAP_LINE_BYTES: usize = 16 * 1024;
const LOOPBACK_IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutationState {
    Prepared,
    IntentLogged,
    Confirmed,
    FailedPreSend,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteProvider {
    Gmail,
    MicrosoftGraph,
    Smtp,
    Imap,
    ManageSieve,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntentRecord {
    pub request_id: String,
    pub account_id: String,
    pub op: String,
    pub payload_sha256: String,
    pub state: MutationState,
    pub receipt_id: Option<String>,
}

impl IntentRecord {
    /// Serializes this record in compact `MORROWJ1` wire format (no secrets).
    pub fn encode_morrowj1(&self) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(self).map_err(|_| Error {
            code: "journal_encode_failed",
            message: "Failed to encode intent journal record",
            status: 500,
            retryable: false,
        })?;
        let mut out = Vec::with_capacity(INTENT_JOURNAL_MAGIC.len() + 4 + json.len());
        out.extend_from_slice(INTENT_JOURNAL_MAGIC);
        let len = u32::try_from(json.len()).map_err(|_| Error {
            code: "journal_encode_failed",
            message: "Intent journal record too large",
            status: 400,
            retryable: false,
        })?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&json);
        Ok(out)
    }

    /// Parses a `MORROWJ1` record strictly checking magic header and declared length.
    pub fn decode_morrowj1(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 12 || &bytes[..8] != INTENT_JOURNAL_MAGIC {
            return Err(Error {
                code: "journal_corrupt",
                message: "Intent journal header mismatch",
                status: 422,
                retryable: false,
            });
        }
        let len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        if bytes.len() != 12 + len {
            return Err(Error {
                code: "journal_corrupt",
                message: "Intent journal payload length mismatch",
                status: 422,
                retryable: false,
            });
        }
        serde_json::from_slice(&bytes[12..]).map_err(|_| Error {
            code: "journal_corrupt",
            message: "Intent journal payload invalid JSON",
            status: 422,
            retryable: false,
        })
    }
}

pub fn payload_sha256_hex(payload: &[u8]) -> String {
    let digest = Sha256::digest(payload);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[derive(Debug, Default)]
pub struct UnknownQuarantine {
    quarantined_request_ids: BTreeSet<String>,
    quarantined_tuples: BTreeSet<(String, String, String)>,
}

impl UnknownQuarantine {
    pub fn is_quarantined(
        &self,
        request_id: &str,
        account_id: &str,
        op: &str,
        payload_sha256: &str,
    ) -> bool {
        self.quarantined_request_ids.contains(request_id)
            || self.quarantined_tuples.contains(&(
                account_id.to_owned(),
                op.to_owned(),
                payload_sha256.to_owned(),
            ))
    }

    pub fn insert(&mut self, request_id: &str, account_id: &str, op: &str, payload_sha256: &str) {
        self.quarantined_request_ids.insert(request_id.to_owned());
        self.quarantined_tuples.insert((
            account_id.to_owned(),
            op.to_owned(),
            payload_sha256.to_owned(),
        ));
    }
}

/// Persists prepared mutation intent (`MORROWJ1`) before any network write and
/// blocks retries or `requestId` reissues once a mutation reaches `Unknown`.
#[derive(Debug, Default)]
pub struct IntentJournal {
    records: BTreeMap<String, IntentRecord>,
    frames: Vec<Vec<u8>>,
    pub quarantine: UnknownQuarantine,
}

impl IntentJournal {
    pub fn prepare_and_log(
        &mut self,
        request_id: &str,
        account_id: &str,
        op: &str,
        payload: &[u8],
    ) -> Result<IntentRecord> {
        if request_id.trim().is_empty() || account_id.trim().is_empty() || op.trim().is_empty() {
            return Err(Error {
                code: "invalid_write_intent",
                message: "Write intent requires requestId, accountId and op",
                status: 400,
                retryable: false,
            });
        }
        let payload_sha256 = payload_sha256_hex(payload);
        if self
            .quarantine
            .is_quarantined(request_id, account_id, op, &payload_sha256)
        {
            return Err(Error {
                code: "unknown_mutation_quarantined",
                message: "Previous write outcome is unknown; automatic retry and requestId reissue are blocked",
                status: 409,
                retryable: false,
            });
        }
        if let Some(existing) = self.records.get(request_id) {
            if existing.state == MutationState::Unknown {
                return Err(Error {
                    code: "unknown_mutation_quarantined",
                    message: "Previous write outcome is unknown; automatic retry and requestId reissue are blocked",
                    status: 409,
                    retryable: false,
                });
            }
            if existing.account_id != account_id
                || existing.op != op
                || existing.payload_sha256 != payload_sha256
            {
                return Err(Error {
                    code: "request_id_conflict",
                    message:
                        "requestId cannot be reused for a different account, operation or payload",
                    status: 409,
                    retryable: false,
                });
            }
            return Ok(existing.clone());
        }

        let record = IntentRecord {
            request_id: request_id.to_owned(),
            account_id: account_id.to_owned(),
            op: op.to_owned(),
            payload_sha256,
            state: MutationState::IntentLogged,
            receipt_id: None,
        };
        let frame = record.encode_morrowj1()?;
        self.frames.push(frame);
        self.records.insert(request_id.to_owned(), record.clone());
        Ok(record)
    }

    pub fn record_outcome(
        &mut self,
        request_id: &str,
        state: MutationState,
        receipt_id: Option<String>,
    ) -> Result<IntentRecord> {
        let Some(existing) = self.records.get_mut(request_id) else {
            return Err(Error {
                code: "missing_write_intent",
                message: "Write outcome cannot be recorded before MORROWJ1 intent log",
                status: 400,
                retryable: false,
            });
        };
        if state == MutationState::Unknown {
            self.quarantine.insert(
                &existing.request_id,
                &existing.account_id,
                &existing.op,
                &existing.payload_sha256,
            );
        }
        existing.state = state;
        existing.receipt_id = receipt_id;
        let updated = existing.clone();
        self.frames.push(updated.encode_morrowj1()?);
        Ok(updated)
    }

    pub fn frames(&self) -> &[Vec<u8>] {
        &self.frames
    }

    pub fn get(&self, request_id: &str) -> Option<&IntentRecord> {
        self.records.get(request_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteOutcome {
    pub provider: WriteProvider,
    pub state: MutationState,
    pub receipt_id: Option<String>,
    pub detail_code: String,
    pub quarantine_required: bool,
}

impl WriteOutcome {
    fn confirmed(provider: WriteProvider, receipt_id: Option<String>, code: &str) -> Self {
        Self {
            provider,
            state: MutationState::Confirmed,
            receipt_id,
            detail_code: code.to_owned(),
            quarantine_required: false,
        }
    }

    fn failed_pre_send(provider: WriteProvider, code: &str) -> Self {
        Self {
            provider,
            state: MutationState::FailedPreSend,
            receipt_id: None,
            detail_code: code.to_owned(),
            quarantine_required: false,
        }
    }

    fn unknown(provider: WriteProvider, code: &str) -> Self {
        Self {
            provider,
            state: MutationState::Unknown,
            receipt_id: None,
            detail_code: code.to_owned(),
            quarantine_required: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoopbackHttpWrite<'a> {
    pub provider: WriteProvider,
    pub port: u16,
    pub method: &'a str,
    pub path: &'a str,
    pub body: &'a str,
    pub allow_empty_202_or_204: bool,
}

/// Executes a single Gmail or Microsoft Graph HTTP write against `127.0.0.1:<port>`.
/// Pre-send connect failures return `FailedPreSend`; once bytes are written,
/// disconnects, timeouts, 408/5xx, or unparseable responses become `Unknown`.
pub fn execute_http_write_loopback(req: &LoopbackHttpWrite<'_>) -> WriteOutcome {
    if !matches!(
        req.provider,
        WriteProvider::Gmail | WriteProvider::MicrosoftGraph
    ) {
        return WriteOutcome::failed_pre_send(req.provider, "unsupported_http_provider");
    }
    if req.method.eq_ignore_ascii_case("GET") || req.method.eq_ignore_ascii_case("HEAD") {
        return WriteOutcome::failed_pre_send(req.provider, "http_write_requires_mutating_method");
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, req.port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, LOOPBACK_IO_TIMEOUT) else {
        return WriteOutcome::failed_pre_send(req.provider, "connect_failed_pre_send");
    };
    let _ = stream.set_read_timeout(Some(LOOPBACK_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(LOOPBACK_IO_TIMEOUT));

    let payload = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        method = req.method,
        path = req.path,
        port = req.port,
        len = req.body.len(),
        body = req.body,
    );
    if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
        return WriteOutcome::unknown(req.provider, "disconnect_during_write");
    }

    let mut raw_bytes = Vec::new();
    if (&mut stream)
        .take((MAX_HTTP_WRITE_RESPONSE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut raw_bytes)
        .is_err()
        || raw_bytes.is_empty()
    {
        return WriteOutcome::unknown(req.provider, "disconnect_after_write");
    }
    if raw_bytes.len() > MAX_HTTP_WRITE_RESPONSE_BYTES {
        return WriteOutcome::unknown(req.provider, "http_response_too_large");
    }
    let Ok(raw) = String::from_utf8(raw_bytes) else {
        return WriteOutcome::unknown(req.provider, "malformed_http_response");
    };
    let Some((head, resp_body)) = raw.split_once("\r\n\r\n") else {
        return WriteOutcome::unknown(req.provider, "malformed_http_response");
    };
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);

    if !(200..300).contains(&status) {
        if status == 408 || status == 429 || status >= 500 || status == 0 {
            return WriteOutcome::unknown(req.provider, &format!("ambiguous_http_{status}"));
        }
        return WriteOutcome::failed_pre_send(req.provider, &format!("rejected_http_{status}"));
    }

    let trimmed = resp_body.trim();
    if trimmed.is_empty() {
        if req.allow_empty_202_or_204 && matches!(status, 202 | 204) {
            return WriteOutcome::confirmed(req.provider, None, "http_confirmed_empty");
        }
        return WriteOutcome::unknown(req.provider, "missing_receipt_body");
    }
    let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return WriteOutcome::unknown(req.provider, "invalid_receipt_json");
    };
    let receipt = json
        .get("id")
        .or_else(|| json.get("messageId"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if receipt.is_some() || (req.allow_empty_202_or_204 && matches!(status, 202 | 204)) {
        WriteOutcome::confirmed(req.provider, receipt, "http_confirmed")
    } else {
        WriteOutcome::unknown(req.provider, "missing_receipt_id")
    }
}

#[derive(Clone)]
pub struct SmtpWriteRequest<'a> {
    pub port: u16,
    pub from: &'a str,
    pub to: &'a str,
    pub auth_plain_base64: &'a str,
    pub raw_rfc5322: &'a str,
}

impl std::fmt::Debug for SmtpWriteRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmtpWriteRequest")
            .field("port", &self.port)
            .field("from", &"[REDACTED]")
            .field("to", &"[REDACTED]")
            .field("auth_plain_base64", &"[REDACTED]")
            .field("raw_rfc5322_len", &self.raw_rfc5322.len())
            .finish()
    }
}

/// Runs a single SMTP submission over `127.0.0.1:<port>`. Fails pre-send on
/// auth or envelope rejection; marks `Unknown` on post-`DATA` disconnect or error.
pub fn execute_smtp_write_loopback(req: &SmtpWriteRequest<'_>) -> WriteOutcome {
    if has_crlf(req.from) || has_crlf(req.to) || has_crlf(req.auth_plain_base64) {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "smtp_invalid_header_chars");
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, req.port));
    let Ok(stream) = TcpStream::connect_timeout(&addr, LOOPBACK_IO_TIMEOUT) else {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "connect_failed_pre_send");
    };
    let _ = stream.set_read_timeout(Some(LOOPBACK_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(LOOPBACK_IO_TIMEOUT));
    let Ok(mut writer) = stream.try_clone() else {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "socket_clone_failed");
    };
    let mut reader = BufReader::new(stream);

    if read_smtp_reply(&mut reader).is_none_or(|(code, _)| code != 220) {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "smtp_greeting_failed");
    }
    if send_line(&mut writer, "EHLO morrow.local").is_err()
        || read_smtp_reply(&mut reader).is_none_or(|(code, _)| code != 250)
    {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "smtp_ehlo_failed");
    }
    if send_line(
        &mut writer,
        &format!("AUTH PLAIN {}", req.auth_plain_base64),
    )
    .is_err()
        || read_smtp_reply(&mut reader).is_none_or(|(code, _)| code != 235)
    {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "smtp_auth_failed");
    }
    if send_line(&mut writer, &format!("MAIL FROM:<{}>", req.from)).is_err()
        || read_smtp_reply(&mut reader).is_none_or(|(code, _)| code != 250)
    {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "smtp_mail_from_rejected");
    }
    if send_line(&mut writer, &format!("RCPT TO:<{}>", req.to)).is_err()
        || read_smtp_reply(&mut reader).is_none_or(|(code, _)| code != 250)
    {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "smtp_rcpt_to_rejected");
    }
    if send_line(&mut writer, "DATA").is_err()
        || read_smtp_reply(&mut reader).is_none_or(|(code, _)| code != 354)
    {
        return WriteOutcome::failed_pre_send(WriteProvider::Smtp, "smtp_data_rejected");
    }

    let body = dot_stuff_smtp_body(req.raw_rfc5322.trim_end_matches("\r\n"));
    if write!(writer, "{body}\r\n.\r\n").is_err() || writer.flush().is_err() {
        return WriteOutcome::unknown(WriteProvider::Smtp, "smtp_disconnect_sending_dot");
    }
    match read_smtp_reply(&mut reader) {
        Some((250, line)) => {
            let _ = send_line(&mut writer, "QUIT");
            WriteOutcome::confirmed(
                WriteProvider::Smtp,
                Some(line.trim().to_owned()),
                "smtp_queued_250",
            )
        }
        Some((code, _)) => {
            WriteOutcome::unknown(WriteProvider::Smtp, &format!("smtp_post_data_{code}"))
        }
        None => WriteOutcome::unknown(WriteProvider::Smtp, "smtp_disconnect_after_dot"),
    }
}

#[derive(Clone)]
pub struct ImapWriteRequest<'a> {
    pub port: u16,
    pub username: &'a str,
    pub secret: &'a str,
    pub command: &'a str,
    pub literal_bytes: Option<&'a [u8]>,
}

impl std::fmt::Debug for ImapWriteRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImapWriteRequest")
            .field("port", &self.port)
            .field("username", &"[REDACTED]")
            .field("secret", &"[REDACTED]")
            .field("command", &self.command)
            .field("literal_len", &self.literal_bytes.map(<[u8]>::len))
            .finish()
    }
}

/// Runs a tagged IMAP mutation command over `127.0.0.1:<port>`, returning
/// `Confirmed` only on tagged `A002 OK` and `Unknown` on post-write ambiguity.
pub fn execute_imap_write_loopback(req: &ImapWriteRequest<'_>) -> WriteOutcome {
    if has_crlf(req.username) || has_crlf(req.secret) || has_crlf(req.command) {
        return WriteOutcome::failed_pre_send(WriteProvider::Imap, "imap_invalid_command_chars");
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, req.port));
    let Ok(stream) = TcpStream::connect_timeout(&addr, LOOPBACK_IO_TIMEOUT) else {
        return WriteOutcome::failed_pre_send(WriteProvider::Imap, "connect_failed_pre_send");
    };
    let _ = stream.set_read_timeout(Some(LOOPBACK_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(LOOPBACK_IO_TIMEOUT));
    let Ok(mut writer) = stream.try_clone() else {
        return WriteOutcome::failed_pre_send(WriteProvider::Imap, "socket_clone_failed");
    };
    let mut reader = BufReader::new(stream);

    if read_imap_line(&mut reader).is_none_or(|line| !line.starts_with("* OK")) {
        return WriteOutcome::failed_pre_send(WriteProvider::Imap, "imap_greeting_failed");
    }
    if send_line(
        &mut writer,
        &format!("A001 LOGIN {} {}", req.username, req.secret),
    )
    .is_err()
        || !wait_imap_tagged_ok(&mut reader, "A001").unwrap_or(false)
    {
        return WriteOutcome::failed_pre_send(WriteProvider::Imap, "imap_auth_failed");
    }

    if let Some(literal) = req.literal_bytes {
        let cmd = format!("A002 {} {{{}}}", req.command, literal.len());
        if send_line(&mut writer, &cmd).is_err()
            || !read_imap_line(&mut reader).is_some_and(|line| line.starts_with('+'))
        {
            return WriteOutcome::failed_pre_send(WriteProvider::Imap, "imap_literal_rejected");
        }
        if writer.write_all(literal).is_err()
            || writer.write_all(b"\r\n").is_err()
            || writer.flush().is_err()
        {
            return WriteOutcome::unknown(WriteProvider::Imap, "imap_disconnect_during_write");
        }
    } else if send_line(&mut writer, &format!("A002 {}", req.command)).is_err() {
        return WriteOutcome::unknown(WriteProvider::Imap, "imap_disconnect_during_write");
    }

    match read_imap_tagged_line(&mut reader, "A002") {
        Some(line) if line.starts_with("A002 OK") => {
            let receipt = extract_bracket_code(&line);
            let _ = send_line(&mut writer, "A003 LOGOUT");
            WriteOutcome::confirmed(WriteProvider::Imap, receipt, "imap_tagged_ok")
        }
        Some(_) => WriteOutcome::unknown(WriteProvider::Imap, "imap_post_write_non_ok"),
        None => WriteOutcome::unknown(WriteProvider::Imap, "imap_disconnect_after_write"),
    }
}

/// Abstract read/write stream so ManageSieve runs over TLS after `STARTTLS`
/// upgrade while `127.0.0.1:0` loopback tests can inject a test upgrade hook.
pub trait LineTransport: Read + Write {}
impl LineTransport for TcpStream {}
impl LineTransport for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {}

pub fn validate_managesieve_port(port: u16, allow_loopback_test_port: bool) -> Result<()> {
    if port == DEFAULT_MANAGESIEVE_PORT || (allow_loopback_test_port && port > 0) {
        return Ok(());
    }
    Err(Error {
        code: "managesieve_port_disallowed",
        message: "ManageSieve must use RFC 5804 port 4190",
        status: 400,
        retryable: false,
    })
}

#[derive(Clone)]
pub struct ManageSievePutRequest<'a> {
    pub port: u16,
    pub allow_loopback_test_port: bool,
    pub auth_plain_base64: &'a str,
    pub script_body: &'a str,
    pub activate: bool,
}

impl std::fmt::Debug for ManageSievePutRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManageSievePutRequest")
            .field("port", &self.port)
            .field("allow_loopback_test_port", &self.allow_loopback_test_port)
            .field("auth_plain_base64", &"[REDACTED]")
            .field("script_body_len", &self.script_body.len())
            .field("activate", &self.activate)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManageSieveSnapshot {
    pub extensions: Vec<String>,
    pub active: String,
    pub script: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SieveReply {
    ok: bool,
    capabilities: BTreeMap<String, String>,
    lines: Vec<String>,
}

/// Connects to a ManageSieve host, negotiates STARTTLS + capabilities + SASL PLAIN,
/// and reads or updates the `"morrow-vacation"` Sieve script.
pub fn execute_managesieve_snapshot<T, F>(
    host: &str,
    port: u16,
    allow_loopback_test_port: bool,
    auth_plain_base64: &str,
    op: ManageSieveOp<'_>,
    upgrade_starttls: F,
) -> Result<ManageSieveSnapshot>
where
    T: LineTransport,
    F: FnOnce(TcpStream) -> io::Result<T>,
{
    validate_managesieve_port(port, allow_loopback_test_port)?;
    if has_crlf(auth_plain_base64) {
        return Err(Error {
            code: "managesieve_invalid_auth",
            message: "ManageSieve credentials must not contain control line breaks",
            status: 400,
            retryable: false,
        });
    }
    let mut stream = if allow_loopback_test_port && host == "127.0.0.1" {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        TcpStream::connect_timeout(&addr, LOOPBACK_IO_TIMEOUT)
    } else {
        use std::net::ToSocketAddrs;
        let addr = (host, port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut it| it.next())
            .ok_or(Error {
                code: "managesieve_connect_failed",
                message: "This IMAP server could not be reached for vacation settings. Morrow will not send local automatic replies.",
                status: 502,
                retryable: true,
            })?;
        TcpStream::connect_timeout(&addr, Duration::from_secs(10))
    }
    .map_err(|_| Error {
        code: "managesieve_connect_failed",
        message: "This IMAP server could not be reached for vacation settings. Morrow will not send local automatic replies.",
        status: 502,
        retryable: true,
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut plain_stream = UnbufferedTcp(&mut stream);
    let greeting = read_managesieve_capabilities(&mut plain_stream).map_err(|_| Error {
        code: "managesieve_greeting_failed",
        message: "ManageSieve server did not send valid RFC 5804 greeting",
        status: 502,
        retryable: true,
    })?;
    if !greeting.ok || !greeting.capabilities.contains_key("STARTTLS") {
        return Err(Error {
            code: "managesieve_starttls_required",
            message: "This IMAP server does not offer a verified vacation connection. Use your provider’s webmail settings.",
            status: 422,
            retryable: false,
        });
    }

    plain_stream
        .0
        .write_all(b"STARTTLS\r\n")
        .and_then(|()| plain_stream.0.flush())
        .map_err(|_| Error {
            code: "managesieve_starttls_failed",
            message: "Failed to send ManageSieve STARTTLS command",
            status: 502,
            retryable: true,
        })?;
    let starttls_reply = read_managesieve_reply(&mut plain_stream).map_err(|_| Error {
        code: "managesieve_starttls_failed",
        message: "Failed reading ManageSieve STARTTLS confirmation",
        status: 502,
        retryable: true,
    })?;
    if !starttls_reply.ok {
        return Err(Error {
            code: "managesieve_starttls_rejected",
            message: "ManageSieve STARTTLS negotiation failed",
            status: 502,
            retryable: false,
        });
    }

    let upgraded = upgrade_starttls(stream).map_err(|_| Error {
        code: "managesieve_tls_upgrade_failed",
        message: "The vacation connection could not be verified. Morrow will not send local automatic replies.",
        status: 502,
        retryable: false,
    })?;
    let mut tls_reader = BufReader::new(upgraded);
    let post_tls_greeting = read_managesieve_capabilities(&mut tls_reader).map_err(|_| Error {
        code: "managesieve_post_tls_greeting_failed",
        message: "Missing fresh ManageSieve capability response after STARTTLS",
        status: 502,
        retryable: false,
    })?;
    if !post_tls_greeting.ok {
        return Err(Error {
            code: "managesieve_post_tls_greeting_failed",
            message: "ManageSieve post-STARTTLS greeting rejected",
            status: 502,
            retryable: false,
        });
    }
    let sieve_exts_str = post_tls_greeting
        .capabilities
        .get("SIEVE")
        .map(String::as_str)
        .unwrap_or("");
    let extensions: Vec<String> = sieve_exts_str
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect();
    if !extensions.iter().any(|ext| ext == "vacation") {
        let _ = send_ms_cmd(tls_reader.get_mut(), "LOGOUT");
        return Err(Error {
            code: "managesieve_vacation_unsupported",
            message: "This IMAP server does not offer server-managed vacation replies. Morrow will not send local automatic replies.",
            status: 422,
            retryable: false,
        });
    }

    let auth_cmd = format!(
        "AUTHENTICATE \"PLAIN\" \"{}\"",
        escape_sieve_quoted(auth_plain_base64)
    );
    if send_ms_cmd(tls_reader.get_mut(), &auth_cmd).is_err() {
        return Err(Error {
            code: "managesieve_auth_failed",
            message: "The mail server rejected vacation access. The existing mailbox connection was retained.",
            status: 403,
            retryable: false,
        });
    }
    let auth_reply = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
        code: "managesieve_auth_failed",
        message: "The mail server rejected vacation access. The existing mailbox connection was retained.",
        status: 403,
        retryable: false,
    })?;
    if !auth_reply.ok {
        return Err(Error {
            code: "managesieve_auth_failed",
            message: "The mail server rejected vacation access. The existing mailbox connection was retained.",
            status: 403,
            retryable: false,
        });
    }

    let list_scripts = |reader: &mut BufReader<T>| -> Result<Vec<(String, bool)>> {
        if send_ms_cmd(reader.get_mut(), "LISTSCRIPTS").is_err() {
            return Err(Error {
                code: "managesieve_list_failed",
                message: "ManageSieve LISTSCRIPTS write failed",
                status: 502,
                retryable: false,
            });
        }
        let reply = read_managesieve_reply(reader).map_err(|_| Error {
            code: "managesieve_list_failed",
            message: "ManageSieve LISTSCRIPTS read failed",
            status: 502,
            retryable: false,
        })?;
        if !reply.ok {
            return Err(Error {
                code: "managesieve_list_failed",
                message: "ManageSieve LISTSCRIPTS rejected",
                status: 502,
                retryable: false,
            });
        }
        let mut out = Vec::new();
        for line in &reply.lines {
            let Some((raw_name, active)) = split_active_script_line(line) else {
                continue;
            };
            let name = raw_name.trim_matches('"').to_owned();
            out.push((name, active));
        }
        Ok(out)
    };

    let scripts = list_scripts(&mut tls_reader)?;
    let active = scripts
        .iter()
        .find(|(_, is_active)| *is_active)
        .map(|(n, _)| n.clone())
        .unwrap_or_default();
    let exists = scripts.iter().any(|(n, _)| n == MANAGESIEVE_SCRIPT_NAME);

    match op {
        ManageSieveOp::Read => {
            let script = if exists {
                if send_ms_cmd(
                    tls_reader.get_mut(),
                    &format!("GETSCRIPT \"{MANAGESIEVE_SCRIPT_NAME}\""),
                )
                .is_err()
                {
                    return Err(Error {
                        code: "managesieve_getscript_failed",
                        message: "ManageSieve GETSCRIPT write failed",
                        status: 502,
                        retryable: false,
                    });
                }
                let get_reply = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
                    code: "managesieve_getscript_failed",
                    message: "ManageSieve GETSCRIPT read failed",
                    status: 502,
                    retryable: false,
                })?;
                if !get_reply.ok {
                    return Err(Error {
                        code: "managesieve_getscript_failed",
                        message: "ManageSieve GETSCRIPT rejected",
                        status: 502,
                        retryable: false,
                    });
                }
                get_reply.lines.first().cloned().unwrap_or_default()
            } else {
                String::new()
            };
            let _ = send_ms_cmd(tls_reader.get_mut(), "LOGOUT");
            let _ = read_managesieve_reply(&mut tls_reader);
            Ok(ManageSieveSnapshot {
                extensions,
                active,
                script,
            })
        }
        ManageSieveOp::Disable => {
            if active == MANAGESIEVE_SCRIPT_NAME {
                if send_ms_cmd(tls_reader.get_mut(), "SETACTIVE \"\"").is_err() {
                    return Err(Error {
                        code: "managesieve_setactive_failed",
                        message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                        status: 502,
                        retryable: false,
                    });
                }
                let rep = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
                    code: "managesieve_setactive_failed",
                    message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                    status: 502,
                    retryable: false,
                })?;
                if !rep.ok {
                    return Err(Error {
                        code: "managesieve_setactive_failed",
                        message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                        status: 502,
                        retryable: false,
                    });
                }
            }
            if exists {
                if send_ms_cmd(
                    tls_reader.get_mut(),
                    &format!("DELETESCRIPT \"{MANAGESIEVE_SCRIPT_NAME}\""),
                )
                .is_err()
                {
                    return Err(Error {
                        code: "managesieve_deletescript_failed",
                        message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                        status: 502,
                        retryable: false,
                    });
                }
                let rep = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
                    code: "managesieve_deletescript_failed",
                    message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                    status: 502,
                    retryable: false,
                })?;
                if !rep.ok {
                    return Err(Error {
                        code: "managesieve_deletescript_failed",
                        message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                        status: 502,
                        retryable: false,
                    });
                }
            }
            let _ = send_ms_cmd(tls_reader.get_mut(), "LOGOUT");
            let _ = read_managesieve_reply(&mut tls_reader);
            Ok(ManageSieveSnapshot {
                extensions,
                active: if active == MANAGESIEVE_SCRIPT_NAME {
                    String::new()
                } else {
                    active
                },
                script: String::new(),
            })
        }
        ManageSieveOp::Put { script_body } => {
            if !active.is_empty() && active != MANAGESIEVE_SCRIPT_NAME {
                let _ = send_ms_cmd(tls_reader.get_mut(), "LOGOUT");
                return Err(Error {
                    code: "sieve_active_conflict",
                    message: "This IMAP server already has an active Sieve script. Morrow will not replace it. Manage vacation replies in your provider’s settings.",
                    status: 409,
                    retryable: false,
                });
            }
            let crlf_body = script_body.replace("\r\n", "\n").replace('\n', "\r\n");
            let put_header = format!(
                "PUTSCRIPT \"{MANAGESIEVE_SCRIPT_NAME}\" {{{}+}}\r\n",
                crlf_body.len()
            );
            if tls_reader
                .get_mut()
                .write_all(put_header.as_bytes())
                .and_then(|()| tls_reader.get_mut().write_all(crlf_body.as_bytes()))
                .and_then(|()| tls_reader.get_mut().write_all(b"\r\n"))
                .and_then(|()| tls_reader.get_mut().flush())
                .is_err()
            {
                return Err(Error {
                    code: "managesieve_putscript_failed",
                    message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                    status: 502,
                    retryable: false,
                });
            }
            let put_reply = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
                code: "managesieve_putscript_failed",
                message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                status: 502,
                retryable: false,
            })?;
            if !put_reply.ok {
                return Err(Error {
                    code: "managesieve_putscript_failed",
                    message: "The mail server rejected the vacation change. Refresh before trying again; Morrow will not retry automatically.",
                    status: 502,
                    retryable: false,
                });
            }
            if send_ms_cmd(
                tls_reader.get_mut(),
                &format!("SETACTIVE \"{MANAGESIEVE_SCRIPT_NAME}\""),
            )
            .is_err()
            {
                return Err(Error {
                    code: "managesieve_setactive_failed",
                    message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                    status: 502,
                    retryable: false,
                });
            }
            let active_reply = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
                code: "managesieve_setactive_failed",
                message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                status: 502,
                retryable: false,
            })?;
            if !active_reply.ok {
                return Err(Error {
                    code: "managesieve_setactive_failed",
                    message: "The mail server rejected the vacation change. Refresh before trying again; Morrow will not retry automatically.",
                    status: 502,
                    retryable: false,
                });
            }
            if send_ms_cmd(
                tls_reader.get_mut(),
                &format!("GETSCRIPT \"{MANAGESIEVE_SCRIPT_NAME}\""),
            )
            .is_err()
            {
                return Err(Error {
                    code: "managesieve_getscript_failed",
                    message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                    status: 502,
                    retryable: false,
                });
            }
            let get_reply = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
                code: "managesieve_getscript_failed",
                message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                status: 502,
                retryable: false,
            })?;
            let readback = get_reply.lines.first().cloned().unwrap_or_default();
            if !get_reply.ok || readback.replace("\r\n", "\n") != crlf_body.replace("\r\n", "\n") {
                return Err(Error {
                    code: "managesieve_readback_mismatch",
                    message: "The provider change could not be confirmed. Refresh provider settings before retrying. Morrow will not retry automatically.",
                    status: 502,
                    retryable: false,
                });
            }
            let _ = send_ms_cmd(tls_reader.get_mut(), "LOGOUT");
            let _ = read_managesieve_reply(&mut tls_reader);
            Ok(ManageSieveSnapshot {
                extensions,
                active: MANAGESIEVE_SCRIPT_NAME.to_owned(),
                script: readback,
            })
        }
    }
}

pub enum ManageSieveOp<'a> {
    Read,
    Disable,
    Put { script_body: &'a str },
}

/// Upgrades a raw TCP stream to verified TLS using `webpki_roots`.
pub fn upgrade_starttls_tls(
    stream: TcpStream,
    host: &str,
) -> io::Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>> {
    use std::sync::Arc;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let conn =
        rustls::ClientConnection::new(Arc::new(config), server_name).map_err(io::Error::other)?;
    Ok(rustls::StreamOwned::new(conn, stream))
}

/// Manages the server-side `"morrow-vacation"` Sieve script strictly via
/// `STARTTLS`, fresh post-`STARTTLS` capability re-read, `LISTSCRIPTS` foreign
/// active-script conflict rejection (`409`), `PUTSCRIPT`, optional `SETACTIVE`,
/// `GETSCRIPT` readback, and `LOGOUT`.
pub fn apply_managesieve_vacation_loopback<T, F>(
    req: &ManageSievePutRequest<'_>,
    upgrade_starttls: F,
) -> Result<WriteOutcome>
where
    T: LineTransport,
    F: FnOnce(TcpStream) -> io::Result<T>,
{
    validate_managesieve_port(req.port, req.allow_loopback_test_port)?;
    if has_crlf(req.auth_plain_base64) {
        return Err(Error {
            code: "managesieve_invalid_auth",
            message: "ManageSieve credentials must not contain control line breaks",
            status: 400,
            retryable: false,
        });
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, req.port));
    let mut stream = TcpStream::connect_timeout(&addr, LOOPBACK_IO_TIMEOUT).map_err(|_| Error {
        code: "managesieve_connect_failed",
        message: "Failed to connect to ManageSieve endpoint",
        status: 503,
        retryable: true,
    })?;
    let _ = stream.set_read_timeout(Some(LOOPBACK_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(LOOPBACK_IO_TIMEOUT));

    let mut plain_stream = UnbufferedTcp(&mut stream);
    let greeting = read_managesieve_capabilities(&mut plain_stream).map_err(|_| Error {
        code: "managesieve_greeting_failed",
        message: "ManageSieve server did not send valid RFC 5804 greeting",
        status: 502,
        retryable: true,
    })?;
    if !greeting.ok || !greeting.capabilities.contains_key("STARTTLS") {
        return Err(Error {
            code: "managesieve_starttls_required",
            message: "ManageSieve server must advertise STARTTLS before authentication",
            status: 422,
            retryable: false,
        });
    }

    plain_stream
        .0
        .write_all(b"STARTTLS\r\n")
        .and_then(|()| plain_stream.0.flush())
        .map_err(|_| Error {
            code: "managesieve_starttls_failed",
            message: "Failed to send ManageSieve STARTTLS command",
            status: 502,
            retryable: true,
        })?;
    let starttls_reply = read_managesieve_reply(&mut plain_stream).map_err(|_| Error {
        code: "managesieve_starttls_failed",
        message: "Failed reading ManageSieve STARTTLS confirmation",
        status: 502,
        retryable: true,
    })?;
    if !starttls_reply.ok {
        return Err(Error {
            code: "managesieve_starttls_rejected",
            message: "ManageSieve STARTTLS negotiation failed",
            status: 502,
            retryable: false,
        });
    }

    let upgraded = upgrade_starttls(stream).map_err(|_| Error {
        code: "managesieve_tls_upgrade_failed",
        message: "Failed upgrading ManageSieve socket after STARTTLS",
        status: 502,
        retryable: false,
    })?;
    let mut tls_reader = BufReader::new(upgraded);

    // RFC 5804 §2.2: server emits fresh capabilities greeting after STARTTLS.
    let post_tls_greeting = read_managesieve_capabilities(&mut tls_reader).map_err(|_| Error {
        code: "managesieve_post_tls_greeting_failed",
        message: "Missing fresh ManageSieve capability response after STARTTLS",
        status: 502,
        retryable: false,
    })?;
    if !post_tls_greeting.ok {
        return Err(Error {
            code: "managesieve_post_tls_greeting_failed",
            message: "ManageSieve post-STARTTLS greeting rejected",
            status: 502,
            retryable: false,
        });
    }
    let sieve_exts = post_tls_greeting
        .capabilities
        .get("SIEVE")
        .map(String::as_str)
        .unwrap_or("");
    if !sieve_exts.split_whitespace().any(|ext| ext == "vacation") {
        let _ = send_ms_cmd(tls_reader.get_mut(), "LOGOUT");
        let _ = read_managesieve_reply(&mut tls_reader);
        return Err(Error {
            code: "managesieve_vacation_unsupported",
            message: "ManageSieve server does not advertise RFC 5230 vacation extension",
            status: 422,
            retryable: false,
        });
    }

    let auth_cmd = format!(
        "AUTHENTICATE \"PLAIN\" \"{}\"",
        escape_sieve_quoted(req.auth_plain_base64)
    );
    if send_ms_cmd(tls_reader.get_mut(), &auth_cmd).is_err() {
        return Err(Error {
            code: "managesieve_auth_failed",
            message: "ManageSieve authentication send failed",
            status: 401,
            retryable: false,
        });
    }
    let auth_reply = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
        code: "managesieve_auth_failed",
        message: "ManageSieve authentication read failed",
        status: 401,
        retryable: false,
    })?;
    if !auth_reply.ok {
        return Err(Error {
            code: "managesieve_auth_failed",
            message: "ManageSieve authentication rejected",
            status: 401,
            retryable: false,
        });
    }

    if send_ms_cmd(tls_reader.get_mut(), "LISTSCRIPTS").is_err() {
        return Err(Error {
            code: "managesieve_list_failed",
            message: "ManageSieve LISTSCRIPTS write failed",
            status: 502,
            retryable: false,
        });
    }
    let list_reply = read_managesieve_reply(&mut tls_reader).map_err(|_| Error {
        code: "managesieve_list_failed",
        message: "ManageSieve LISTSCRIPTS read failed",
        status: 502,
        retryable: false,
    })?;
    if !list_reply.ok {
        return Err(Error {
            code: "managesieve_list_failed",
            message: "ManageSieve LISTSCRIPTS rejected",
            status: 502,
            retryable: false,
        });
    }
    if let Some(foreign) = find_foreign_active_script(&list_reply.lines) {
        let _ = send_ms_cmd(tls_reader.get_mut(), "LOGOUT");
        let _ = read_managesieve_reply(&mut tls_reader);
        return Err(Error {
            code: "sieve_active_conflict",
            message: if foreign.is_empty() {
                "Another Sieve script is active; refusing overwrite"
            } else {
                "Foreign active Sieve script present; refusing to overwrite non-morrow-vacation script"
            },
            status: 409,
            retryable: false,
        });
    }

    let put_header = format!(
        "PUTSCRIPT \"{MANAGESIEVE_SCRIPT_NAME}\" {{{}+}}\r\n",
        req.script_body.len()
    );
    if tls_reader
        .get_mut()
        .write_all(put_header.as_bytes())
        .and_then(|()| tls_reader.get_mut().write_all(req.script_body.as_bytes()))
        .and_then(|()| tls_reader.get_mut().write_all(b"\r\n"))
        .and_then(|()| tls_reader.get_mut().flush())
        .is_err()
    {
        return Ok(WriteOutcome::unknown(
            WriteProvider::ManageSieve,
            "managesieve_putscript_disconnect",
        ));
    }
    let Ok(put_reply) = read_managesieve_reply(&mut tls_reader) else {
        return Ok(WriteOutcome::unknown(
            WriteProvider::ManageSieve,
            "managesieve_putscript_no_reply",
        ));
    };
    if !put_reply.ok {
        return Ok(WriteOutcome::unknown(
            WriteProvider::ManageSieve,
            "managesieve_putscript_non_ok",
        ));
    }

    if req.activate {
        if send_ms_cmd(
            tls_reader.get_mut(),
            &format!("SETACTIVE \"{MANAGESIEVE_SCRIPT_NAME}\""),
        )
        .is_err()
        {
            return Ok(WriteOutcome::unknown(
                WriteProvider::ManageSieve,
                "managesieve_setactive_disconnect",
            ));
        }
        let Ok(active_reply) = read_managesieve_reply(&mut tls_reader) else {
            return Ok(WriteOutcome::unknown(
                WriteProvider::ManageSieve,
                "managesieve_setactive_no_reply",
            ));
        };
        if !active_reply.ok {
            return Ok(WriteOutcome::unknown(
                WriteProvider::ManageSieve,
                "managesieve_setactive_non_ok",
            ));
        }
    }

    if send_ms_cmd(
        tls_reader.get_mut(),
        &format!("GETSCRIPT \"{MANAGESIEVE_SCRIPT_NAME}\""),
    )
    .is_err()
    {
        return Ok(WriteOutcome::unknown(
            WriteProvider::ManageSieve,
            "managesieve_getscript_disconnect",
        ));
    }
    let Ok(get_reply) = read_managesieve_reply(&mut tls_reader) else {
        return Ok(WriteOutcome::unknown(
            WriteProvider::ManageSieve,
            "managesieve_getscript_no_reply",
        ));
    };
    if !get_reply.ok || !get_reply.lines.iter().any(|l| l.contains(req.script_body)) {
        return Ok(WriteOutcome::unknown(
            WriteProvider::ManageSieve,
            "managesieve_readback_mismatch",
        ));
    }

    let _ = send_ms_cmd(tls_reader.get_mut(), "LOGOUT");
    let _ = read_managesieve_reply(&mut tls_reader);
    Ok(WriteOutcome::confirmed(
        WriteProvider::ManageSieve,
        Some(MANAGESIEVE_SCRIPT_NAME.to_owned()),
        "managesieve_confirmed",
    ))
}

fn split_active_script_line(line: &str) -> Option<(&str, bool)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("ACTIVE") {
        return Some(("", true));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() > 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b"ACTIVE") {
        let before = &trimmed[..bytes.len() - 6];
        if before.ends_with(|c: char| c.is_ascii_whitespace()) {
            return Some((before.trim(), true));
        }
    }
    Some((trimmed, false))
}

fn find_foreign_active_script(lines: &[String]) -> Option<String> {
    for line in lines {
        let Some((raw_name, is_active)) = split_active_script_line(line) else {
            continue;
        };
        if !is_active {
            continue;
        }
        let name = raw_name.trim_matches('"');
        if name != MANAGESIEVE_SCRIPT_NAME {
            return Some(name.to_owned());
        }
    }
    None
}

fn has_crlf(value: &str) -> bool {
    value.contains('\r') || value.contains('\n')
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

fn escape_sieve_quoted(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn send_ms_cmd<W: Write>(writer: &mut W, cmd: &str) -> io::Result<()> {
    writer.write_all(cmd.as_bytes())?;
    writer.write_all(b"\r\n")?;
    writer.flush()
}

trait SieveRead: Read {
    fn next_line(&mut self, out: &mut String) -> io::Result<usize>;
}

struct UnbufferedTcp<'a>(&'a mut TcpStream);

impl Read for UnbufferedTcp<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    out: &mut String,
) -> io::Result<usize> {
    out.clear();
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        let nl = available.iter().position(|&b| b == b'\n');
        let take = nl.map_or(available.len(), |idx| idx + 1);
        if buf.len().saturating_add(take) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "protocol line exceeds maximum size",
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if nl.is_some() {
            break;
        }
    }
    let s = String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let len = s.len();
    out.push_str(&s);
    Ok(len)
}

impl SieveRead for UnbufferedTcp<'_> {
    fn next_line(&mut self, out: &mut String) -> io::Result<usize> {
        out.clear();
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match self.0.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    if buf.len() >= MAX_MANAGESIEVE_LINE_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "ManageSieve line exceeds maximum size",
                        ));
                    }
                    buf.push(byte[0]);
                    if byte[0] == b'\n' {
                        break;
                    }
                }
                Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        let s =
            String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let len = s.len();
        out.push_str(&s);
        Ok(len)
    }
}

impl<R: Read> SieveRead for BufReader<R> {
    fn next_line(&mut self, out: &mut String) -> io::Result<usize> {
        read_bounded_line(self, MAX_MANAGESIEVE_LINE_BYTES, out)
    }
}

fn read_managesieve_capabilities<R: SieveRead>(reader: &mut R) -> io::Result<SieveReply> {
    read_managesieve_reply_inner(reader, true)
}

fn read_managesieve_reply<R: SieveRead>(reader: &mut R) -> io::Result<SieveReply> {
    read_managesieve_reply_inner(reader, false)
}

fn read_managesieve_reply_inner<R: SieveRead>(
    reader: &mut R,
    expect_capabilities: bool,
) -> io::Result<SieveReply> {
    let mut capabilities = BTreeMap::new();
    let mut lines = Vec::new();
    let mut total_lines: usize = 0;
    let mut total_bytes: usize = 0;
    loop {
        let mut raw_line = String::new();
        let read = reader.next_line(&mut raw_line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "ManageSieve EOF",
            ));
        }
        total_lines = total_lines.saturating_add(1);
        total_bytes = total_bytes.saturating_add(read);
        if total_lines > MAX_MANAGESIEVE_REPLY_LINES || total_bytes > MAX_MANAGESIEVE_REPLY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ManageSieve reply exceeds maximum size",
            ));
        }
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line == "OK" || line.starts_with("OK ") || line.starts_with("OK\t") {
            return Ok(SieveReply {
                ok: true,
                capabilities,
                lines,
            });
        }
        if line == "NO" || line.starts_with("NO ") || line == "BYE" || line.starts_with("BYE ") {
            return Ok(SieveReply {
                ok: false,
                capabilities,
                lines,
            });
        }
        if expect_capabilities {
            if let Some((key, val)) = parse_quoted_capability(line) {
                capabilities.insert(key, val);
                continue;
            }
        }
        if line.starts_with('{') && line.ends_with('}') {
            if let Ok(literal_len) = line[1..line.len() - 1]
                .trim_end_matches('+')
                .parse::<usize>()
            {
                if literal_len > MAX_MANAGESIEVE_LITERAL_BYTES
                    || total_bytes.saturating_add(literal_len) > MAX_MANAGESIEVE_REPLY_BYTES
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ManageSieve literal exceeds maximum size",
                    ));
                }
                let mut buf = vec![0u8; literal_len];
                reader.read_exact(&mut buf)?;
                total_bytes = total_bytes.saturating_add(literal_len);
                let mut trailing = String::new();
                let trailing_read = reader.next_line(&mut trailing)?;
                total_bytes = total_bytes.saturating_add(trailing_read);
                if total_bytes > MAX_MANAGESIEVE_REPLY_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ManageSieve reply exceeds maximum size",
                    ));
                }
                let trailing = trailing.trim_end_matches(['\r', '\n']);
                let mut item = String::from_utf8_lossy(&buf).into_owned();
                if !trailing.is_empty() {
                    item.push_str(trailing);
                }
                lines.push(item);
                continue;
            }
        }
        lines.push(line.to_owned());
    }
}

fn parse_quoted_capability(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix('"')?;
    let end_key = rest.find('"')?;
    let key = &rest[..end_key];
    let after_key = rest[end_key + 1..].trim_start();
    if after_key.is_empty() {
        return Some((key.to_owned(), String::new()));
    }
    let val_rest = after_key.strip_prefix('"')?;
    let end_val = val_rest.find('"')?;
    Some((key.to_owned(), val_rest[..end_val].to_owned()))
}

fn send_line<W: Write>(writer: &mut W, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\r\n")?;
    writer.flush()
}

fn read_smtp_reply<R: BufRead>(reader: &mut R) -> Option<(u16, String)> {
    let mut line = String::new();
    let mut total_lines: usize = 0;
    let mut total_bytes: usize = 0;
    loop {
        let read = read_bounded_line(reader, MAX_SMTP_LINE_BYTES, &mut line).ok()?;
        if read == 0 {
            return None;
        }
        total_lines = total_lines.saturating_add(1);
        total_bytes = total_bytes.saturating_add(read);
        if total_lines > MAX_SMTP_REPLY_LINES || total_bytes > MAX_SMTP_REPLY_BYTES {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let code_str = trimmed.get(..3)?;
        if !code_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let code = code_str.parse::<u16>().ok()?;
        match trimmed.as_bytes().get(3).copied() {
            None => return Some((code, String::new())),
            Some(b'-') => continue,
            Some(b' ') => {
                let text = trimmed.get(4..)?.trim_start().to_owned();
                return Some((code, text));
            }
            Some(_) => return None,
        }
    }
}

fn read_imap_line<R: BufRead>(reader: &mut R) -> Option<String> {
    let mut line = String::new();
    if read_bounded_line(reader, MAX_IMAP_LINE_BYTES, &mut line).ok()? == 0 {
        return None;
    }
    Some(line.trim_end_matches(['\r', '\n']).to_owned())
}

fn wait_imap_tagged_ok<R: BufRead>(reader: &mut R, tag: &str) -> Option<bool> {
    let line = read_imap_tagged_line(reader, tag)?;
    Some(line.starts_with(&format!("{tag} OK")))
}

fn read_imap_tagged_line<R: BufRead>(reader: &mut R, tag: &str) -> Option<String> {
    let prefix = format!("{tag} ");
    for _ in 0..32 {
        let line = read_imap_line(reader)?;
        if line.starts_with(&prefix) {
            return Some(line);
        }
    }
    None
}

fn extract_bracket_code(line: &str) -> Option<String> {
    let start = line.find('[')?;
    let end = line[start + 1..].find(']')?;
    Some(line[start + 1..start + 1 + end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn intent_journal_unknown_quarantine_blocks_reissue() {
        let mut journal = IntentJournal::default();
        let entry = journal
            .prepare_and_log("req-1", "acct-1", "smtp.send", b"hello")
            .unwrap();
        assert_eq!(entry.state, MutationState::IntentLogged);
        let decoded = IntentRecord::decode_morrowj1(&journal.frames()[0]).unwrap();
        assert_eq!(decoded, entry);

        journal
            .record_outcome("req-1", MutationState::Unknown, None)
            .unwrap();
        assert_eq!(
            journal
                .prepare_and_log("req-1", "acct-1", "smtp.send", b"hello")
                .unwrap_err()
                .code,
            "unknown_mutation_quarantined"
        );
        assert_eq!(
            journal
                .prepare_and_log("req-1", "acct-2", "gmail.send", b"other")
                .unwrap_err()
                .code,
            "unknown_mutation_quarantined"
        );
        // Same (account_id, op, payload) with a brand-new requestId must remain quarantined.
        assert_eq!(
            journal
                .prepare_and_log("req-reissued", "acct-1", "smtp.send", b"hello")
                .unwrap_err()
                .code,
            "unknown_mutation_quarantined"
        );
        // Dot-stuffing & CRLF injection guard checks.
        assert_eq!(
            dot_stuff_smtp_body(".hidden\r\n..dot\nok"),
            "..hidden\r\n...dot\r\nok"
        );
        assert_eq!(
            execute_smtp_write_loopback(&SmtpWriteRequest {
                port: 1,
                from: "a@b.test\r\nRCPT TO:<evil@b.test>",
                to: "c@d.test",
                auth_plain_base64: "AHUAcw==",
                raw_rfc5322: "hi",
            })
            .detail_code,
            "smtp_invalid_header_chars"
        );
    }

    #[test]
    fn managesieve_rejects_foreign_active_script_with_409() {
        assert_eq!(
            validate_managesieve_port(4191, false).unwrap_err().code,
            "managesieve_port_disallowed"
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            sock.write_all(b"\"IMPLEMENTATION\" \"MorrowTest\"\r\n\"STARTTLS\"\r\nOK\r\n")
                .unwrap();
            let mut cmd = String::new();
            reader.read_line(&mut cmd).unwrap();
            assert_eq!(cmd.trim(), "STARTTLS");
            sock.write_all(b"OK \"Begin TLS\"\r\n").unwrap();
            sock.write_all(b"\"SIEVE\" \"fileinto vacation\"\r\n\"SASL\" \"PLAIN\"\r\nOK\r\n")
                .unwrap();
            cmd.clear();
            reader.read_line(&mut cmd).unwrap();
            assert!(cmd.starts_with("AUTHENTICATE \"PLAIN\""));
            sock.write_all(b"OK\r\n").unwrap();
            cmd.clear();
            reader.read_line(&mut cmd).unwrap();
            assert_eq!(cmd.trim(), "LISTSCRIPTS");
            sock.write_all(b"\"user-custom\" ACTIVE\r\nOK\r\n").unwrap();
            cmd.clear();
            reader.read_line(&mut cmd).unwrap();
            assert_eq!(cmd.trim(), "LOGOUT");
            sock.write_all(b"OK\r\n").unwrap();
        });

        let err = apply_managesieve_vacation_loopback(
            &ManageSievePutRequest {
                port,
                allow_loopback_test_port: true,
                auth_plain_base64: "AHVzZXIAc2VjcmV0",
                script_body: "require [\"vacation\"];\nvacation \"Out\";",
                activate: true,
            },
            Ok,
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(err.code, "sieve_active_conflict");
        assert_eq!(err.status, 409);
    }

    #[test]
    fn managesieve_rejects_foreign_literal_active_script_with_409() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            sock.write_all(b"\"IMPLEMENTATION\" \"MorrowTest\"\r\n\"STARTTLS\"\r\nOK\r\n")
                .unwrap();
            let mut cmd = String::new();
            reader.read_line(&mut cmd).unwrap();
            assert_eq!(cmd.trim(), "STARTTLS");
            sock.write_all(b"OK \"Begin TLS\"\r\n").unwrap();
            sock.write_all(b"\"SIEVE\" \"fileinto vacation\"\r\n\"SASL\" \"PLAIN\"\r\nOK\r\n")
                .unwrap();
            cmd.clear();
            reader.read_line(&mut cmd).unwrap();
            assert!(cmd.starts_with("AUTHENTICATE \"PLAIN\""));
            sock.write_all(b"OK\r\n").unwrap();
            cmd.clear();
            reader.read_line(&mut cmd).unwrap();
            assert_eq!(cmd.trim(), "LISTSCRIPTS");
            sock.write_all(b"{9}\r\nmy-ACTIVE\r\n{11}\r\nuser-custom ACTIVE\r\nOK\r\n")
                .unwrap();
            cmd.clear();
            reader.read_line(&mut cmd).unwrap();
            assert_eq!(cmd.trim(), "LOGOUT");
            sock.write_all(b"OK\r\n").unwrap();
        });

        let err = apply_managesieve_vacation_loopback(
            &ManageSievePutRequest {
                port,
                allow_loopback_test_port: true,
                auth_plain_base64: "AHVzZXIAc2VjcmV0",
                script_body: "require [\"vacation\"];\nvacation \"Out\";",
                activate: true,
            },
            Ok,
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(err.code, "sieve_active_conflict");
        assert_eq!(err.status, 409);

        // Inactive literal script ending in "ACTIVE" must not trigger conflict, while own literal active script is allowed.
        let inactive_and_self =
            b"{9}\r\nmy-ACTIVE\r\n{15+}\r\nmorrow-vacation ACTIVE\r\nOK\r\n";
        let reply = read_managesieve_reply(&mut BufReader::new(inactive_and_self.as_slice())).unwrap();
        assert_eq!(find_foreign_active_script(&reply.lines), None);
    }

    #[test]
    fn write_requests_redact_secrets_and_bodies_in_debug() {
        let smtp = SmtpWriteRequest {
            port: 587,
            from: "secret-sender@example.test",
            to: "secret-recipient@example.test",
            auth_plain_base64: "AHNlY3JldC10b2tlbg==",
            raw_rfc5322: "Subject: TopSecretBody\r\n\r\nPrivate content",
        };
        let smtp_dbg = format!("{smtp:?}");
        assert!(!smtp_dbg.contains("secret-sender"));
        assert!(!smtp_dbg.contains("secret-recipient"));
        assert!(!smtp_dbg.contains("AHNlY3JldC10b2tlbg=="));
        assert!(!smtp_dbg.contains("TopSecretBody"));
        assert!(smtp_dbg.contains("[REDACTED]"));

        let imap = ImapWriteRequest {
            port: 993,
            username: "secret-user",
            secret: "super-secret-pass",
            command: "APPEND Sent",
            literal_bytes: Some(b"secret-body"),
        };
        let imap_dbg = format!("{imap:?}");
        assert!(!imap_dbg.contains("secret-user"));
        assert!(!imap_dbg.contains("super-secret-pass"));
        assert!(!imap_dbg.contains("secret-body"));
        assert!(imap_dbg.contains("APPEND Sent"));
        assert!(imap_dbg.contains("[REDACTED]"));

        let sieve = ManageSievePutRequest {
            port: 4190,
            allow_loopback_test_port: false,
            auth_plain_base64: "AHVzZXIAc2VjcmV0",
            script_body: "vacation \"Private out-of-office text\";",
            activate: true,
        };
        let sieve_dbg = format!("{sieve:?}");
        assert!(!sieve_dbg.contains("AHVzZXIAc2VjcmV0"));
        assert!(!sieve_dbg.contains("Private out-of-office"));
        assert!(sieve_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn w1b_read_smtp_reply_handles_non_ascii_without_panic() {
        use std::io::BufReader;
        assert_eq!(read_smtp_reply(&mut BufReader::new("é€\r\n".as_bytes())), None);
        assert_eq!(read_smtp_reply(&mut BufReader::new("12é\r\n".as_bytes())), None);
        assert_eq!(read_smtp_reply(&mut BufReader::new("250é\r\n".as_bytes())), None);
        assert_eq!(
            read_smtp_reply(&mut BufReader::new("250 OK\r\n".as_bytes())),
            Some((250, "OK".to_owned()))
        );
    }

    #[test]
    fn managesieve_listscripts_preserves_unflagged_quoted_script() {
        let list_bytes = b"\"morrow-vacation\"\r\n\"other-script\" ACTIVE\r\nOK\r\n";
        let reply = read_managesieve_reply(&mut BufReader::new(list_bytes.as_slice())).unwrap();
        assert!(reply.ok);
        assert!(reply.capabilities.is_empty());
        assert_eq!(
            reply.lines,
            vec!["\"morrow-vacation\"".to_owned(), "\"other-script\" ACTIVE".to_owned()]
        );

        let cap_bytes = b"\"STARTTLS\"\r\n\"SIEVE\" \"fileinto vacation\"\r\nOK\r\n";
        let greeting =
            read_managesieve_capabilities(&mut BufReader::new(cap_bytes.as_slice())).unwrap();
        assert!(greeting.ok);
        assert_eq!(greeting.capabilities.get("STARTTLS").map(String::as_str), Some(""));
        assert_eq!(
            greeting.capabilities.get("SIEVE").map(String::as_str),
            Some("fileinto vacation")
        );
        assert!(greeting.lines.is_empty());
    }

    #[test]
    fn managesieve_and_smtp_readers_enforce_bounds() {
        let long_ms_line = format!("{}\r\nOK\r\n", "a".repeat(MAX_MANAGESIEVE_LINE_BYTES + 1));
        assert!(read_managesieve_reply(&mut BufReader::new(long_ms_line.as_bytes())).is_err());

        let too_many_ms_lines = format!("{}OK\r\n", "\"s\"\r\n".repeat(MAX_MANAGESIEVE_REPLY_LINES));
        assert!(read_managesieve_reply(&mut BufReader::new(too_many_ms_lines.as_bytes())).is_err());

        let oversized_total_ms = format!(
            "{{{0}}}\r\n{1}\r\n{{{0}}}\r\n{1}\r\n{{{0}}}\r\n{1}\r\nOK\r\n",
            200 * 1024,
            "x".repeat(200 * 1024)
        );
        assert!(read_managesieve_reply(&mut BufReader::new(oversized_total_ms.as_bytes())).is_err());

        let long_smtp_line = format!("250 {}\r\n", "b".repeat(MAX_SMTP_LINE_BYTES));
        assert_eq!(read_smtp_reply(&mut BufReader::new(long_smtp_line.as_bytes())), None);

        let too_many_smtp_lines = format!("{}250 OK\r\n", "250-cap\r\n".repeat(MAX_SMTP_REPLY_LINES));
        assert_eq!(
            read_smtp_reply(&mut BufReader::new(too_many_smtp_lines.as_bytes())),
            None
        );

        let big_smtp_cont = format!("250-{}\r\n", "c".repeat(4000));
        let oversized_total_smtp = format!("{}250 OK\r\n", big_smtp_cont.repeat(18));
        assert_eq!(
            read_smtp_reply(&mut BufReader::new(oversized_total_smtp.as_bytes())),
            None
        );
    }

    #[test]
    fn w7_http_write_loopback_and_imap_line_enforce_bounds() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf);
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"id\":\"");
            let chunk = vec![b'a'; 64 * 1024];
            for _ in 0..33 {
                if sock.write_all(&chunk).is_err() {
                    break;
                }
            }
            let _ = sock.write_all(b"\"}");
            let _ = sock.flush();
        });

        let outcome = execute_http_write_loopback(&LoopbackHttpWrite {
            provider: WriteProvider::Gmail,
            port,
            method: "POST",
            path: "/gmail/v1/users/me/settings/filters",
            body: r#"{"criteria":{"from":"a@b.test"}}"#,
            allow_empty_202_or_204: false,
        });
        server.join().unwrap();
        assert_eq!(outcome.state, MutationState::Unknown);
        assert_eq!(outcome.detail_code, "http_response_too_large");

        let long_imap_line = format!("* OK {}\r\n", "x".repeat(16 * 1024));
        assert_eq!(
            read_imap_line(&mut BufReader::new(long_imap_line.as_bytes())),
            None
        );
        assert_eq!(
            read_imap_line(&mut BufReader::new(b"* OK Ready\r\n".as_slice())),
            Some("* OK Ready".to_owned())
        );
    }
}
