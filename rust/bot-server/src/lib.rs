#![forbid(unsafe_code)]

pub mod ipc;
mod manage;
pub mod runtime_bridge;
mod strict_json;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::HeaderMap;
use hyper::{server::conn::http1, service::service_fn, Method, Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};
use subtle::ConstantTimeEq;
use time::format_description::well_known::Iso8601;
use time::OffsetDateTime;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

pub const PORT: u16 = 47831;
const PATH: &str = "/api/bot/v1/call";
pub(crate) const API_VERSION: &str = "1.0";
pub(crate) const CAPABILITY: &str = "com.coke1120.morrow-mail/bot-access";
const MAX_TRANSPORT: usize = 48 * 1024;
const MAX_REQUEST: usize = 8 * 1024;
const MAX_HEADERS: usize = 16 * 1024;
pub(crate) const MAX_RESPONSE: usize = 128 * 1024;
const BODY_DEADLINE: Duration = Duration::from_secs(30);
const MAX_CONNECTIONS: usize = 32;

#[derive(Deserialize)]
pub(crate) struct Contract {
    pub(crate) operations: BTreeMap<String, Operation>,
    pub(crate) errors: BTreeMap<String, ErrorSpec>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Operation {
    pub(crate) caps: Vec<String>,
    pub(crate) params: Vec<String>,
    pub(crate) request_bytes: usize,
    pub(crate) response_timeout_ms: u64,
    pub(crate) request_id: String,
}

#[derive(Deserialize)]
pub(crate) struct ErrorSpec {
    status: u16,
    message: String,
    retryable: bool,
    action: Option<String>,
}

pub(crate) fn contract() -> &'static Contract {
    static CONTRACT: OnceLock<Contract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!("../contract.json")).expect("valid bot contract")
    })
}

pub(crate) fn is_known_error_code(code: &str) -> bool {
    contract().errors.contains_key(code)
}

#[derive(Clone)]
pub struct Grant {
    pub client_id: String,
    pub installation_id: String,
    pub verifier: [u8; 32],
    pub revision: u64,
    pub expires_at: Option<SystemTime>,
    pub account_ids: Vec<String>,
    pub capabilities: Vec<String>,
}

pub struct Call {
    pub request_id: Option<String>,
    pub operation: String,
    pub params: Value,
}

pub struct Reply {
    pub data: Value,
    pub meta: Value,
}

/// Stable public error code with optional receipt fields. Never pass internal error details.
#[derive(Debug)]
pub struct Failure {
    pub code: &'static str,
    pub retry_after_ms: Option<u64>,
    pub audit_id: Option<String>,
    pub state: Option<String>,
    pub message_id: Option<String>,
}

impl From<&'static str> for Failure {
    fn from(code: &'static str) -> Self {
        Self {
            code,
            retry_after_ms: None,
            audit_id: None,
            state: None,
            message_id: None,
        }
    }
}

/// The owner supplies live grant snapshots and owns operation validation, audit,
/// rate budgets and durable write receipts. Execute must tolerate cancellation
/// after claiming a receipt, and must never perform the same write again on replay.
pub trait Backend: Send + Sync + 'static {
    /// Disabled, revoked, corrupt and missing grants all return None.
    fn grant(&self, key_id: &str) -> Option<Grant>;

    fn execute(
        &self,
        grant: Grant,
        call: Call,
    ) -> impl Future<Output = Result<Reply, Failure>> + Send;
}

pub async fn bind(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await
}

/// Serves the supplied loopback listener until shutdown, draining admitted sockets.
pub async fn serve<B: Backend>(
    listener: TcpListener,
    backend: B,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let address = listener.local_addr()?;
    if address.ip() != Ipv4Addr::LOCALHOST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPv4 loopback required",
        ));
    }
    let backend = Arc::new(backend);
    let host = Arc::new(address.to_string());
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (socket, _) = accepted?;
                let backend = Arc::clone(&backend);
                let host = Arc::clone(&host);
                connections.spawn(async move {
                    let service = service_fn(|request| async {
                        Ok::<_, Infallible>(handle(request, &host, &*backend).await)
                    });
                    let connection = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(2))
                        .max_headers(40)
                        .max_buf_size(MAX_HEADERS + 1024)
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(socket), service);
                    let _ = timeout(Duration::from_secs(67), connection).await;
                });
            }
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
    Ok(())
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let entries = headers.get_all(name);
    let mut values = entries.iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn bearer(value: &str) -> Option<(&str, [u8; 32])> {
    let token = value.trim().strip_prefix("Bearer ")?;
    let (key, secret) = token.strip_prefix("mmb_v1_")?.split_once('.')?;
    let alphabet = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    };
    if !(8..=32).contains(&key.len())
        || !(40..=80).contains(&secret.len())
        || !alphabet(key)
        || !alphabet(secret)
    {
        return None;
    }
    let mut digest = Sha256::new();
    digest.update(b"morrow-bot-v1\0");
    digest.update(token);
    Some((key, digest.finalize().into()))
}

fn valid_grant(backend: &impl Backend, key: &str, digest: &[u8; 32]) -> Option<Grant> {
    let grant = backend.grant(key);
    let verifier = grant.as_ref().map_or(&[1; 32], |grant| &grant.verifier);
    if !bool::from(verifier.ct_eq(digest)) {
        return None;
    }
    grant.filter(|grant| {
        grant
            .expires_at
            .is_none_or(|expiry| expiry > SystemTime::now())
    })
}

fn unchanged(backend: &impl Backend, key: &str, digest: &[u8; 32], grant: &Grant) -> bool {
    valid_grant(backend, key, digest).is_some_and(|current| {
        current.client_id == grant.client_id
            && current.installation_id == grant.installation_id
            && current.revision == grant.revision
            && current.capabilities == grant.capabilities
            && current.account_ids == grant.account_ids
    })
}

fn marker(value: &str) -> bool {
    value.len() <= 1024
        && value.bytes().all(|byte| (32..=126).contains(&byte))
        && strict_json::parse(value.as_bytes(), 4)
            .is_ok_and(|json| json.get(CAPABILITY) == Some(&json!([{ "readBridge": true }])))
}

fn request_id(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .map(str::to_owned)
}

fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn observed_at() -> String {
    use time::format_description::well_known::iso8601::{Config, TimePrecision};
    const CONFIG: u128 = Config::DEFAULT
        .set_time_precision(TimePrecision::Second {
            decimal_digits: std::num::NonZeroU8::new(3),
        })
        .encode();
    // Match JavaScript's millisecond UTC form.
    OffsetDateTime::now_utc()
        .format(&Iso8601::<CONFIG>)
        .expect("valid UTC timestamp")
}

fn response(status: u16, body: Bytes, retry_after: Option<u64>) -> Response<Full<Bytes>> {
    let mut response = Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff")
        .header("content-length", body.len());
    if let Some(ms) = retry_after.filter(|ms| *ms != 0) {
        response = response.header("retry-after", ms.div_ceil(1000));
    }
    response.body(Full::new(body)).expect("valid response")
}

fn error(
    failure: Failure,
    status: Option<u16>,
    id: Option<&str>,
    installation: Option<&str>,
    operation: &str,
) -> Response<Full<Bytes>> {
    let (code, spec) = contract()
        .errors
        .get_key_value(failure.code)
        .unwrap_or_else(|| contract().errors.get_key_value("INTERNAL").unwrap());
    let mut detail = json!({ "code": code, "message": spec.message, "retryable": spec.retryable });
    if let Some(action) = &spec.action {
        detail["action"] = json!(action);
    }
    if let Some(ms) = failure.retry_after_ms.filter(|ms| *ms != 0) {
        detail["retryAfterMs"] = json!(ms);
    }
    for (key, field) in [("auditId", failure.audit_id), ("state", failure.state)] {
        if let Some(field) = field.filter(|value| value.len() <= 120) {
            detail[key] = json!(field);
        }
    }
    if let Some(message_id) = failure.message_id.filter(|id| !id.is_empty()) {
        detail["messageId"] = json!(message_id);
    }
    let mut meta = json!({ "observedAt": observed_at(), "source": "host" });
    if matches!(operation, "mail.attachment.get" | "mail.send") {
        meta["contentTrust"] = json!("untrusted_mail_data");
    }
    let installation = if code == "UNAUTHENTICATED" {
        None
    } else {
        installation
    };
    let envelope = json!({
        "apiVersion": API_VERSION, "requestId": id, "installationId": installation,
        "ok": false, "error": detail, "meta": meta,
    });
    let mut buffer = ResponseBuffer::default();
    if serde_json::to_writer(&mut buffer, &envelope).is_err() {
        return error("INTERNAL".into(), None, id, None, operation);
    }
    response(
        status.unwrap_or(spec.status),
        Bytes::from(buffer.0),
        failure.retry_after_ms,
    )
}

#[derive(Default)]
struct ResponseBuffer(Vec<u8>);

impl Write for ResponseBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_RESPONSE - self.0.len() {
            return Err(io::Error::other("bot response exceeds limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn handle<B: Backend>(
    request: Request<Incoming>,
    host: &str,
    backend: &B,
) -> Response<Full<Bytes>> {
    let early = |code, status| error(Failure::from(code), status, None, None, "");
    let headers = request.headers();
    if headers
        .iter()
        .map(|(key, value)| key.as_str().len() + value.len())
        .sum::<usize>()
        > MAX_HEADERS
    {
        return early("REQUEST_TOO_LARGE", None);
    }
    if headers.contains_key("origin") {
        return early("FORBIDDEN", None);
    }
    if request.uri().path() != PATH {
        return early("INVALID_REQUEST", Some(404));
    }
    if request.uri().query().is_some() || request.uri().authority().is_some() {
        return early("INVALID_REQUEST", None);
    }
    if request.method() != Method::POST {
        return early("INVALID_REQUEST", Some(405));
    }
    if !header(headers, "host").is_some_and(|value| value == host || value == "127.0.0.1") {
        return early("FORBIDDEN", None);
    }
    let content_type = header(headers, "content-type").unwrap_or_default();
    let content_type = content_type
        .to_ascii_lowercase()
        .replace(char::is_whitespace, "");
    if !matches!(
        content_type.as_str(),
        "application/json" | "application/json;charset=utf-8"
    ) {
        return early("INVALID_REQUEST", Some(415));
    }
    if headers.contains_key("content-encoding")
        || !header(headers, "accept").is_some_and(|value| {
            value.split(',').any(|part| {
                part.trim()
                    .to_ascii_lowercase()
                    .starts_with("application/json")
            })
        })
    {
        return early("INVALID_REQUEST", None);
    }
    let Some((key, digest)) = header(headers, "authorization")
        .filter(|value| value.len() <= 512)
        .and_then(bearer)
    else {
        return early("UNAUTHENTICATED", None);
    };
    let key = key.to_owned();
    let Some(grant) = valid_grant(backend, &key, &digest) else {
        return early("UNAUTHENTICATED", None);
    };
    let installation = Some(grant.installation_id.as_str());
    let rejected = |code, status| error(Failure::from(code), status, None, installation, "");
    if !header(headers, "tailscale-app-capabilities").is_some_and(marker) {
        return rejected("FORBIDDEN", None);
    }
    let body = match timeout(
        BODY_DEADLINE,
        Limited::new(request.into_body(), MAX_TRANSPORT).collect(),
    )
    .await
    {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(cause)) if cause.is::<http_body_util::LengthLimitError>() => {
            return rejected("REQUEST_TOO_LARGE", None);
        }
        Err(_) => return rejected("INVALID_REQUEST", Some(408)),
        Ok(Err(_)) => return rejected("INVALID_REQUEST", None),
    };
    let parsed = strict_json::parse(&body, 8).unwrap_or(Value::Null);
    let operation = parsed["operation"].as_str().unwrap_or_default();
    let rule = contract().operations.get(operation);
    if body.len() > rule.map_or(MAX_REQUEST, |rule| rule.request_bytes) {
        return rejected("REQUEST_TOO_LARGE", None);
    }
    const FIELDS: [&str; 5] = [
        "apiVersion",
        "requestId",
        "installationId",
        "operation",
        "params",
    ];
    if !parsed.as_object().is_some_and(|object| {
        object.len() == FIELDS.len() && FIELDS.iter().all(|key| object.contains_key(*key))
    }) {
        return rejected("INVALID_REQUEST", None);
    }
    let id = request_id(&parsed["requestId"]);
    let invalid = |code| error(Failure::from(code), None, id.as_deref(), installation, "");
    if parsed["apiVersion"] != API_VERSION {
        return invalid("UNSUPPORTED_VERSION");
    }
    if !parsed["installationId"]
        .as_str()
        .is_some_and(|value| value.eq_ignore_ascii_case(&grant.installation_id))
    {
        return invalid("INSTALLATION_MISMATCH");
    }
    if !unchanged(backend, &key, &digest, &grant) {
        return error("UNAUTHENTICATED".into(), None, id.as_deref(), None, "");
    }
    let Some(rule) = rule else {
        return invalid("UNKNOWN_OPERATION");
    };
    let fail = |failure: Failure| error(failure, None, id.as_deref(), installation, operation);
    if rule
        .caps
        .iter()
        .any(|cap| !grant.capabilities.contains(cap))
    {
        return fail("FORBIDDEN".into());
    }
    let params = &parsed["params"];
    if !params
        .as_object()
        .is_some_and(|object| object.keys().all(|key| rule.params.contains(key)))
        || rule.request_id == "required-uuid" && !id.as_deref().is_some_and(uuid)
    {
        return fail("INVALID_REQUEST".into());
    }
    if rule.params.iter().any(|key| key == "accountId") {
        let account = params["accountId"].as_str().filter(|id| {
            (1..=120).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
        });
        let Some(account) = account else {
            return fail("INVALID_REQUEST".into());
        };
        if !grant.account_ids.iter().any(|id| id == account) {
            return fail("FORBIDDEN".into());
        }
    }
    let call = Call {
        request_id: id.clone(),
        operation: operation.to_owned(),
        params: params.clone(),
    };
    let result = timeout(
        Duration::from_millis(rule.response_timeout_ms),
        backend.execute(grant.clone(), call),
    )
    .await;
    if !unchanged(backend, &key, &digest, &grant) {
        return error("UNAUTHENTICATED".into(), None, id.as_deref(), None, "");
    }
    match result {
        Ok(Ok(reply)) => {
            let mut buffer = ResponseBuffer::default();
            if serde_json::to_writer(
                &mut buffer,
                &json!({
                    "apiVersion": API_VERSION, "requestId": id, "installationId": installation,
                    "ok": true, "data": reply.data, "meta": reply.meta,
                }),
            )
            .is_err()
            {
                return fail("INTERNAL".into());
            }
            response(200, Bytes::from(buffer.0), None)
        }
        Ok(Err(failure)) => fail(failure),
        Err(_) if operation == "mail.send" => fail("SEND_OUTCOME_UNKNOWN".into()),
        Err(_) if matches!(operation, "mail.archive" | "mail.mark_read" | "mail.trash") => {
            fail("WRITE_OUTCOME_UNCONFIRMED".into())
        }
        Err(_) => fail("HOST_NOT_READY".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oversized_failure_uses_a_bounded_internal_error() {
        let mut failure = Failure::from("SEND_REJECTED");
        failure.message_id = Some("x".repeat(MAX_RESPONSE));
        let reply = error(failure, None, None, None, "mail.send");
        assert_eq!(reply.status(), 500);
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        assert!(body.len() <= MAX_RESPONSE);
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "INTERNAL");
        assert!(body["error"].get("messageId").is_none());
    }

    #[test]
    fn bearer_matches_the_pairing_digest_and_strict_token_shape() {
        let token = format!("mmb_v1_fixture1.{}", "x".repeat(43));
        let input = format!("Bearer {token}");
        let (key, digest) = bearer(&input).unwrap();
        assert_eq!(key, "fixture1");
        assert_eq!(
            digest,
            <[u8; 32]>::from(Sha256::digest(format!("morrow-bot-v1\0{token}")))
        );
        assert!(bearer(&format!("bearer {token}")).is_none());
        assert!(bearer(&format!("{input}.")).is_none());
    }

    #[tokio::test]
    async fn mail_write_timeouts_return_unconfirmed_non_retryable_while_reads_stay_host_not_ready() {
        struct SlowBackend {
            grant: Grant,
        }
        impl Backend for SlowBackend {
            fn grant(&self, key_id: &str) -> Option<Grant> {
                (key_id == "fixture1").then(|| self.grant.clone())
            }
            async fn execute(&self, _grant: Grant, _call: Call) -> Result<Reply, Failure> {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Err("INTERNAL".into())
            }
        }

        let token = format!("mmb_v1_fixture1.{}", "x".repeat(43));
        let (_, digest) = bearer(&format!("Bearer {token}")).unwrap();
        let install_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_owned();
        let grant = Grant {
            client_id: "client-1".to_owned(),
            installation_id: install_id.clone(),
            verifier: digest,
            revision: 1,
            expires_at: None,
            account_ids: vec!["acct-1".to_owned()],
            capabilities: vec![
                "draft.proposals.create".to_owned(),
                "mail.archive".to_owned(),
                "mail.read_state.write".to_owned(),
                "mail.trash".to_owned(),
            ],
        };
        let listener = bind(0).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(
            listener,
            SlowBackend { grant },
            async {
                let _ = stop_rx.await;
            },
        ));

        let send_call = |operation: &'static str, params: Value| {
            let token = token.clone();
            let install_id = install_id.clone();
            tokio::task::spawn_blocking(move || {
                use std::io::{Read, Write};
                let body = json!({
                    "apiVersion": API_VERSION,
                    "requestId": "11111111-1111-4111-8111-111111111111",
                    "installationId": install_id,
                    "operation": operation,
                    "params": params,
                })
                .to_string();
                let req = format!(
                    "POST {PATH} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json\r\nAuthorization: Bearer {token}\r\nTailscale-App-Capabilities: {{\"com.coke1120.morrow-mail/bot-access\":[{{\"readBridge\":true}}]}}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let mut stream = std::net::TcpStream::connect(addr).unwrap();
                stream.write_all(req.as_bytes()).unwrap();
                let mut raw = String::new();
                stream.read_to_string(&mut raw).unwrap();
                let (head, json_body) = raw.split_once("\r\n\r\n").unwrap();
                let status: u16 = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap();
                let parsed: Value = serde_json::from_str(json_body).unwrap();
                (status, parsed)
            })
        };

        let (arch, mark, trash, read) = tokio::join!(
            send_call("mail.archive", json!({ "accountId": "acct-1", "messageId": "m1" })),
            send_call("mail.mark_read", json!({ "accountId": "acct-1", "messageId": "m1", "isRead": true })),
            send_call("mail.trash", json!({ "accountId": "acct-1", "messageId": "m1" })),
            send_call("draft.proposals.list", json!({ "accountId": "acct-1", "limit": 5 })),
        );
        let (arch, mark, trash, read) = (
            arch.unwrap(),
            mark.unwrap(),
            trash.unwrap(),
            read.unwrap(),
        );

        let _ = stop_tx.send(());
        let _ = server.await;

        for (label, (status, body)) in [("archive", arch), ("mark_read", mark), ("trash", trash)] {
            assert_eq!(status, 409, "{label}: {body}");
            assert_eq!(body["error"]["code"], "WRITE_OUTCOME_UNCONFIRMED", "{label}: {body}");
            assert_eq!(body["error"]["retryable"], false, "{label}: {body}");
        }
        assert_eq!(read.0, 503);
        assert_eq!(read.1["error"]["code"], "HOST_NOT_READY");
        assert_eq!(read.1["error"]["retryable"], true);
    }
}
