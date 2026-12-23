#![forbid(unsafe_code)]

use std::{
    fs::{self, OpenOptions},
    future::poll_fn,
    io::Read,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    pin::pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::Poll,
    thread,
    time::Duration,
};

use jiff::Timestamp;
use morrow_ai_assistant::read_writing_brief;
use morrow_compose_assist::draft::{draft_block_reason, draft_request, escape_html_chunk};
use morrow_ipc_dispatcher::{session::WindowKey, Window};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::runtime::Builder;

use super::{now_epoch_ms, LiveCore, PlatformEffects};

const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_MODEL: &str = "grok-4.7";
const CHATGPT_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
const API_KEY_SECRET: &str = "ai:api_key";
const LEGACY_API_KEY_SECRET: &str = "ai-config";
const CHATGPT_SECRET: &str = "ai:chatgpt_credentials";

const MAX_AI_JSON_BYTES: u64 = 1024 * 1024;
const MAX_DRAFT_STREAM_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(45);
const TOTAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);

const KEYCHAIN_LOCKED_MSG: &str =
    "Secure credential storage is locked or denied. Unlock Keychain / credential storage and try again.";

pub(crate) struct ActiveDraftHandle {
    pub(crate) window_key: WindowKey,
    pub(crate) cancelled: Arc<AtomicBool>,
}

struct DraftFinalizeGuard<'a, E: PlatformEffects> {
    core: &'a LiveCore<E>,
    window_key: WindowKey,
    req_id: String,
    cancelled: Arc<AtomicBool>,
    terminal_sent: bool,
}

impl<E: PlatformEffects> Drop for DraftFinalizeGuard<'_, E> {
    fn drop(&mut self) {
        if self.terminal_sent {
            return;
        }
        let removed_self = remove_if_same_handle(self.core, &self.req_id, &self.cancelled);
        if removed_self && !self.cancelled.load(Ordering::Acquire) {
            emit_draft_event(
                self.core,
                self.window_key,
                json!({
                    "reqId": self.req_id,
                    "type": "error",
                    "message": "Draft generation failed unexpectedly.",
                }),
            );
        }
    }
}

pub(crate) enum DraftBackend {
    ApiKey {
        url: String,
        model: String,
        api_key: String,
    },
    ChatGpt {
        url: String,
        model: String,
        access_token: String,
    },
}

impl DraftBackend {
    pub(crate) fn secret(&self) -> Option<&str> {
        match self {
            Self::ApiKey { api_key, .. } => Some(api_key.as_str()),
            Self::ChatGpt { access_token, .. } => Some(access_token.as_str()),
        }
    }

    pub(crate) fn metadata(&self) -> (String, String, String, bool) {
        match self {
            Self::ApiKey { url, model, .. } => {
                if let Ok(parsed) = Url::parse(url) {
                    let query_note = if parsed.query().is_some_and(|q| !q.is_empty()) {
                        " (with query parameters)"
                    } else {
                        ""
                    };
                    let destination = format!(
                        "{}{}{}",
                        parsed.origin().ascii_serialization(),
                        parsed.path(),
                        query_note
                    );
                    let host = parsed.host_str().unwrap_or("");
                    let host_port = match parsed.port() {
                        Some(port) => format!("{host}:{port}"),
                        None => host.to_owned(),
                    };
                    let host_lower = host.to_ascii_lowercase();
                    let local = matches!(
                        host_lower.as_str(),
                        "localhost" | "127.0.0.1" | "::1" | "[::1]"
                    );
                    let label = format!("API / custom endpoint · {host_port}");
                    (destination, model.clone(), label, local)
                } else {
                    (
                        url.clone(),
                        model.clone(),
                        "API / custom endpoint".to_owned(),
                        false,
                    )
                }
            }
            Self::ChatGpt { url, model, .. } => (
                url.clone(),
                model.clone(),
                "OpenAI · ChatGPT".to_owned(),
                false,
            ),
        }
    }

    pub(crate) fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        match self {
            Self::ApiKey {
                url,
                model,
                api_key,
            } => {
                h.update(b"api_key\0");
                h.update(url.as_bytes());
                h.update(b"\0");
                h.update(model.as_bytes());
                h.update(b"\0");
                h.update(api_key.as_bytes());
            }
            Self::ChatGpt {
                url,
                model,
                access_token,
            } => {
                h.update(b"chatgpt\0");
                h.update(url.as_bytes());
                h.update(b"\0");
                h.update(model.as_bytes());
                h.update(b"\0");
                h.update(access_token.as_bytes());
            }
        }
        sha256_hex_bytes(&h.finalize())
    }
}

pub(crate) fn sha256_hex_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) enum DraftStreamError {
    Cancelled,
    Message(String),
}

#[derive(Debug, Default)]
pub(crate) struct AiCompletionMeta {
    pub(crate) finish_reason: Option<String>,
}

pub(crate) struct AiRequestOptions<'a> {
    pub(crate) temperature: f64,
    pub(crate) max_tokens: Option<u32>,
    pub(crate) max_stream_bytes: usize,
    pub(crate) chunk_timeout: Duration,
    pub(crate) connect_timeout_msg: &'a str,
    pub(crate) stream_timeout_msg: &'a str,
    pub(crate) chatgpt_timeout_msg: &'a str,
}

#[derive(Default)]
#[cfg_attr(test, allow(dead_code))]
pub(crate) struct EnvOverrides {
    base_url: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
}

impl EnvOverrides {
    pub(crate) fn runtime() -> Self {
        #[cfg(test)]
        {
            Self::default()
        }
        #[cfg(not(test))]
        {
            Self::from_process()
        }
    }
}

#[cfg(not(test))]
impl EnvOverrides {
    fn from_process() -> Self {
        let non_empty = |key: &str| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        Self {
            base_url: non_empty("MORROW_AI_BASE_URL"),
            model: non_empty("MORROW_AI_MODEL"),
            api_key: non_empty("MORROW_AI_API_KEY").or_else(|| non_empty("XAI_API_KEY")),
        }
    }
}

pub(crate) fn cancel_window_drafts<E: PlatformEffects>(core: &LiveCore<E>, window_key: WindowKey) {
    core.with_state(|state| {
        state.active_drafts.retain(|_, handle| {
            if handle.window_key == window_key {
                handle.cancelled.store(true, Ordering::Release);
                false
            } else {
                true
            }
        });
    });
}

pub(crate) fn handle_start<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    payload: &Value,
) -> Value {
    core.with_state(|state| state.live_reads += 1);
    if !matches!(window_key.window(), Window::Main | Window::Compose) {
        return json!({ "error": "Unsupported channel" });
    }
    let Some(req_id) = payload["reqId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return json!({ "value": super::error_envelope("invalid-draft-request", "Missing reqId") });
    };
    let body = payload.get("body").unwrap_or(&Value::Null);
    match draft_block_reason(body) {
        Ok(Some(reason)) => {
            return json!({ "value": super::error_envelope("invalid-draft-body", reason) });
        }
        Err(code) => {
            return json!({ "value": super::error_envelope(code, "Invalid draft request body.") });
        }
        Ok(None) => {}
    }

    let rules = read_writing_brief(&core.directory);
    let req = match draft_request(req_id, body, &rules) {
        Ok(req) => req,
        Err(err) => {
            return json!({ "value": super::error_envelope("invalid-draft-body", err) });
        }
    };

    let cancelled = Arc::new(AtomicBool::new(false));
    let handle = ActiveDraftHandle {
        window_key,
        cancelled: Arc::clone(&cancelled),
    };
    core.with_state(|state| {
        if let Some(prev) = state.active_drafts.insert(req_id.to_owned(), handle) {
            prev.cancelled.store(true, Ordering::Release);
        }
    });

    if core.live_draft_worker_enabled() {
        let worker_core = core.clone_without_scheduler();
        let req_id_owned = req_id.to_owned();
        let system_prompt = req.system.clone();
        let user_prompt = String::from_utf16_lossy(&req.user);
        let cancel_flag = Arc::clone(&cancelled);
        let spawn_res = thread::Builder::new()
            .name("morrow-ai-draft".to_owned())
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    run_live_draft_write(
                        &worker_core,
                        window_key,
                        &req_id_owned,
                        &system_prompt,
                        &user_prompt,
                        cancel_flag,
                    );
                }));
            });
        if spawn_res.is_err() {
            let _ = remove_if_same_handle(core, req_id, &cancelled);
            cancelled.store(true, Ordering::Release);
            return json!({
                "value": super::error_envelope(
                    "draft-worker-unavailable",
                    "Could not start draft generation."
                )
            });
        }
    }

    json!({
        "value": {
            "success": true,
            "data": {
                "reqId": req_id,
                "system": req.system,
                "userUnits": req.user.len(),
            }
        }
    })
}

pub(crate) fn handle_cancel<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    payload: &Value,
) -> Value {
    core.with_state(|state| state.live_reads += 1);
    if !matches!(window_key.window(), Window::Main | Window::Compose) {
        return json!({ "error": "Unsupported channel" });
    }
    let Some(req_id) = payload["reqId"].as_str().filter(|s| !s.is_empty()) else {
        return json!({ "value": { "success": true, "data": false } });
    };
    let cancelled = core.with_state(|state| {
        if state
            .active_drafts
            .get(req_id)
            .is_some_and(|handle| handle.window_key == window_key)
        {
            if let Some(handle) = state.active_drafts.remove(req_id) {
                handle.cancelled.store(true, Ordering::Release);
                return true;
            }
        }
        false
    });
    let mut reply = json!({ "value": { "success": true, "data": true, "cancelled": cancelled } });
    if cancelled {
        reply["aiDraftWriteEvent"] = json!({
            "reqId": req_id,
            "type": "error",
            "message": "Draft write cancelled.",
        });
    }
    reply
}

fn remove_if_same_handle<E: PlatformEffects>(
    core: &LiveCore<E>,
    req_id: &str,
    cancelled: &Arc<AtomicBool>,
) -> bool {
    core.with_state(|state| {
        if state
            .active_drafts
            .get(req_id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.cancelled, cancelled))
        {
            state.active_drafts.remove(req_id);
            true
        } else {
            false
        }
    })
}

fn emit_draft_event<E: PlatformEffects>(core: &LiveCore<E>, window_key: WindowKey, payload: Value) {
    let published = core.with_session(|session| {
        if session.document_for(window_key).is_none() {
            return false;
        }
        session
            .publish_to_window(window_key, "aiDraftWrite:event", payload)
            .is_ok()
    });
    if published {
        core.notify_event_wake();
    }
}

fn finish_with_terminal<E: PlatformEffects>(guard: &mut DraftFinalizeGuard<'_, E>, payload: Value) {
    let still_active = remove_if_same_handle(guard.core, &guard.req_id, &guard.cancelled);
    guard.terminal_sent = true;
    if still_active && !guard.cancelled.load(Ordering::Acquire) {
        emit_draft_event(guard.core, guard.window_key, payload);
    }
}

fn run_live_draft_write<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    req_id: &str,
    system_prompt: &str,
    user_prompt: &str,
    cancelled: Arc<AtomicBool>,
) {
    let mut guard = DraftFinalizeGuard {
        core,
        window_key,
        req_id: req_id.to_owned(),
        cancelled: Arc::clone(&cancelled),
        terminal_sent: false,
    };

    if cancelled.load(Ordering::Acquire) {
        guard.terminal_sent = true;
        return;
    }

    let env = EnvOverrides::runtime();

    let backend = match resolve_draft_backend(core, &env) {
        Ok(backend) => backend,
        Err(message) => {
            core.push_debug_line("aiDraftWrite", "config resolution failed");
            finish_with_terminal(
                &mut guard,
                json!({
                    "reqId": req_id,
                    "type": "error",
                    "message": message,
                }),
            );
            return;
        }
    };

    let shared = match shared_or_build_ai_http(core) {
        Ok(shared) => shared,
        Err(message) => {
            finish_with_terminal(
                &mut guard,
                json!({
                    "reqId": req_id,
                    "type": "error",
                    "message": message,
                }),
            );
            return;
        }
    };

    let secret_ref = backend.secret();

    let mut plain_text = String::new();
    let mut emitted_non_ws = false;
    let stream_res = shared.rt.handle().block_on(async {
        tokio::time::timeout(
            TOTAL_REQUEST_TIMEOUT,
            execute_draft_request(
                &shared.client,
                &backend,
                system_prompt,
                user_prompt,
                &cancelled,
                |piece| {
                    if cancelled.load(Ordering::Acquire) || piece.is_empty() {
                        return;
                    }
                    plain_text.push_str(piece);
                    let to_emit = if emitted_non_ws {
                        piece
                    } else if plain_text.trim().is_empty() {
                        return;
                    } else {
                        emitted_non_ws = true;
                        plain_text.as_str()
                    };
                    let normalized = to_emit.replace("\r\n", "\n");
                    let utf16: Vec<u16> = normalized.encode_utf16().collect();
                    let escaped = String::from_utf16_lossy(&escape_html_chunk(&utf16));
                    if !escaped.is_empty() && !cancelled.load(Ordering::Acquire) {
                        emit_draft_event(
                            core,
                            window_key,
                            json!({
                                "reqId": req_id,
                                "type": "chunk",
                                "data": escaped,
                            }),
                        );
                    }
                },
            ),
        )
        .await
    });

    match stream_res {
        Ok(Ok(())) => {
            if cancelled.load(Ordering::Acquire) {
                guard.terminal_sent = true;
                return;
            }
            if plain_text.trim().is_empty() {
                finish_with_terminal(
                    &mut guard,
                    json!({
                        "reqId": req_id,
                        "type": "error",
                        "message": "The model returned an empty draft.",
                    }),
                );
            } else {
                finish_with_terminal(
                    &mut guard,
                    json!({
                        "reqId": req_id,
                        "type": "done",
                    }),
                );
            }
        }
        Ok(Err(DraftStreamError::Cancelled)) => {
            guard.terminal_sent = true;
        }
        Ok(Err(DraftStreamError::Message(msg))) => {
            let safe = sanitize_error_message(&msg, secret_ref);
            core.push_debug_line("aiDraftWrite", &safe);
            finish_with_terminal(
                &mut guard,
                json!({
                    "reqId": req_id,
                    "type": "error",
                    "message": safe,
                }),
            );
        }
        Err(_) => {
            let safe = "AI draft request timed out. Please try again.";
            core.push_debug_line("aiDraftWrite", safe);
            finish_with_terminal(
                &mut guard,
                json!({
                    "reqId": req_id,
                    "type": "error",
                    "message": safe,
                }),
            );
        }
    }
}

#[derive(Clone)]
pub(crate) struct SharedAiHttp {
    pub(crate) client: Client,
    pub(crate) rt: Arc<tokio::runtime::Runtime>,
}

pub(crate) fn build_ai_http_client() -> Result<Client, reqwest::Error> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_max_idle_per_host(4)
        .pool_idle_timeout(Duration::from_secs(20))
        .user_agent("MorrowMail/2")
        .build()
}

pub(crate) fn shared_or_build_ai_http<E: PlatformEffects>(
    core: &LiveCore<E>,
) -> Result<SharedAiHttp, &'static str> {
    let mut guard = match core.ai_http_client.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(shared) = guard.as_ref() {
        return Ok(shared.clone());
    }
    let rt = Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("morrow-ai-io")
        .enable_all()
        .build()
        .map_err(|_| "Could not initialize AI network runtime.")?;
    let client = {
        let _enter = rt.enter();
        build_ai_http_client().map_err(|_| "Could not initialize AI HTTP client.")?
    };
    let shared = SharedAiHttp {
        client,
        rt: Arc::new(rt),
    };
    *guard = Some(shared.clone());
    Ok(shared)
}

async fn await_cancellable<F, T>(
    fut: F,
    cancelled: &AtomicBool,
    timeout_dur: Duration,
    timeout_msg: &str,
) -> Result<T, DraftStreamError>
where
    F: std::future::Future<Output = Result<T, reqwest::Error>>,
{
    let mut pinned = pin!(fut);
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + CANCEL_POLL_INTERVAL,
        CANCEL_POLL_INTERVAL,
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let timed = tokio::time::timeout(
        timeout_dur,
        poll_fn(|cx| {
            if cancelled.load(Ordering::Acquire) {
                return Poll::Ready(Err(DraftStreamError::Cancelled));
            }
            if let Poll::Ready(res) = pinned.as_mut().poll(cx) {
                return Poll::Ready(
                    res.map_err(|err| DraftStreamError::Message(classify_reqwest_failure(&err))),
                );
            }
            while interval.poll_tick(cx).is_ready() {}
            Poll::Pending
        }),
    )
    .await;

    match timed {
        Ok(res) => res,
        Err(_) => Err(DraftStreamError::Message(timeout_msg.to_owned())),
    }
}

async fn read_next_chunk(
    resp: &mut reqwest::Response,
    cancelled: &AtomicBool,
    chunk_timeout: Duration,
    stream_timeout_msg: &str,
) -> Result<Option<Vec<u8>>, DraftStreamError> {
    let chunk =
        await_cancellable(resp.chunk(), cancelled, chunk_timeout, stream_timeout_msg).await?;
    Ok(chunk.map(|bytes| bytes.to_vec()))
}

async fn read_bounded_response_bytes(
    resp: &mut reqwest::Response,
    cancelled: &AtomicBool,
    limit: usize,
    chunk_timeout: Duration,
    stream_timeout_msg: &str,
) -> Result<Vec<u8>, DraftStreamError> {
    let mut out = Vec::new();
    while let Some(chunk) =
        read_next_chunk(resp, cancelled, chunk_timeout, stream_timeout_msg).await?
    {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(DraftStreamError::Message(
                "AI response exceeds the output limit.".to_owned(),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn execute_draft_request<F>(
    client: &Client,
    backend: &DraftBackend,
    system_prompt: &str,
    user_prompt: &str,
    cancelled: &AtomicBool,
    on_chunk: F,
) -> Result<(), DraftStreamError>
where
    F: FnMut(&str),
{
    let opts = AiRequestOptions {
        temperature: 0.4,
        max_tokens: None,
        max_stream_bytes: MAX_DRAFT_STREAM_BYTES,
        chunk_timeout: CHUNK_TIMEOUT,
        connect_timeout_msg: "AI draft request timed out connecting to the provider.",
        stream_timeout_msg: "AI draft stream timed out waiting for the next chunk.",
        chatgpt_timeout_msg: "ChatGPT connection was interrupted. Retry when ready.",
    };
    execute_ai_request(
        client,
        backend,
        system_prompt,
        user_prompt,
        &opts,
        cancelled,
        on_chunk,
    )
    .await
    .map(|_| ())
}

pub(crate) async fn execute_ai_request<F>(
    client: &Client,
    backend: &DraftBackend,
    system_prompt: &str,
    user_prompt: &str,
    opts: &AiRequestOptions<'_>,
    cancelled: &AtomicBool,
    mut on_chunk: F,
) -> Result<AiCompletionMeta, DraftStreamError>
where
    F: FnMut(&str),
{
    match backend {
        DraftBackend::ApiKey {
            url,
            model,
            api_key,
        } => {
            let mut body = json!({
                "model": model,
                "messages": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": user_prompt },
                ],
                "temperature": opts.temperature,
                "stream": true,
            });
            if let Some(max_tokens) = opts.max_tokens {
                body["max_tokens"] = json!(max_tokens);
            }
            let payload_bytes = serde_json::to_vec(&body)
                .map_err(|err| DraftStreamError::Message(err.to_string()))?;
            let req = client
                .post(url)
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(
                    reqwest::header::ACCEPT,
                    "text/event-stream, application/json",
                )
                .body(payload_bytes);
            let mut resp = await_cancellable(
                req.send(),
                cancelled,
                opts.chunk_timeout,
                opts.connect_timeout_msg,
            )
            .await?;

            let status = resp.status();
            if !status.is_success() {
                let raw = read_bounded_response_bytes(
                    &mut resp,
                    cancelled,
                    MAX_ERROR_BODY_BYTES,
                    opts.chunk_timeout,
                    opts.stream_timeout_msg,
                )
                .await
                .unwrap_or_default();
                return Err(DraftStreamError::Message(format_api_http_error(
                    status.as_u16(),
                    &raw,
                )));
            }

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if content_type.contains("text/event-stream") {
                stream_chat_completions_sse(
                    &mut resp,
                    cancelled,
                    opts.max_stream_bytes,
                    opts.chunk_timeout,
                    opts.stream_timeout_msg,
                    &mut on_chunk,
                )
                .await
            } else if content_type.contains("application/json") {
                let bytes = read_bounded_response_bytes(
                    &mut resp,
                    cancelled,
                    opts.max_stream_bytes,
                    opts.chunk_timeout,
                    opts.stream_timeout_msg,
                )
                .await?;
                let (text, finish_reason) = extract_json_completion_response(&bytes)?;
                if !text.is_empty() {
                    on_chunk(&text);
                }
                Ok(AiCompletionMeta { finish_reason })
            } else {
                // Unknown or missing Content-Type: sniff first non-whitespace byte.
                let bytes = read_bounded_response_bytes(
                    &mut resp,
                    cancelled,
                    opts.max_stream_bytes,
                    opts.chunk_timeout,
                    opts.stream_timeout_msg,
                )
                .await?;
                let trimmed = bytes.iter().copied().find(|b| !b.is_ascii_whitespace());
                if trimmed == Some(b'{') {
                    let (text, finish_reason) = extract_json_completion_response(&bytes)?;
                    if !text.is_empty() {
                        on_chunk(&text);
                    }
                    Ok(AiCompletionMeta { finish_reason })
                } else {
                    let finish_reason = process_chat_completions_sse_buffer(&bytes, &mut on_chunk)?;
                    Ok(AiCompletionMeta { finish_reason })
                }
            }
        }
        DraftBackend::ChatGpt {
            url,
            model,
            access_token,
        } => {
            let body = json!({
                "model": model,
                "store": false,
                "stream": true,
                "input": [
                    { "role": "developer", "content": system_prompt },
                    { "role": "user", "content": user_prompt },
                ],
            });
            let payload_bytes = serde_json::to_vec(&body)
                .map_err(|err| DraftStreamError::Message(err.to_string()))?;
            let req = client
                .post(url)
                .header(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {access_token}"),
                )
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .body(payload_bytes);
            let mut resp = await_cancellable(
                req.send(),
                cancelled,
                opts.chunk_timeout,
                opts.chatgpt_timeout_msg,
            )
            .await?;

            let status = resp.status();
            if !status.is_success() {
                let raw = read_bounded_response_bytes(
                    &mut resp,
                    cancelled,
                    MAX_ERROR_BODY_BYTES,
                    opts.chunk_timeout,
                    opts.stream_timeout_msg,
                )
                .await
                .unwrap_or_default();
                return Err(DraftStreamError::Message(format_chatgpt_http_error(
                    status.as_u16(),
                    &raw,
                )));
            }

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !content_type.contains("text/event-stream") {
                return Err(DraftStreamError::Message(
                    "ChatGPT returned an invalid or empty event stream.".to_owned(),
                ));
            }

            stream_chatgpt_responses_sse(
                &mut resp,
                cancelled,
                status.as_u16(),
                opts.max_stream_bytes,
                opts.chunk_timeout,
                opts.stream_timeout_msg,
                &mut on_chunk,
            )
            .await?;
            Ok(AiCompletionMeta {
                finish_reason: Some("completed".to_owned()),
            })
        }
    }
}

async fn stream_sse_lines<F>(
    resp: &mut reqwest::Response,
    cancelled: &AtomicBool,
    max_stream_bytes: usize,
    chunk_timeout: Duration,
    stream_timeout_msg: &str,
    invalid_utf8_msg: &str,
    mut on_line: F,
) -> Result<(), DraftStreamError>
where
    F: FnMut(&str) -> Result<bool, DraftStreamError>,
{
    let mut raw_buf = Vec::new();
    let mut total_bytes = 0usize;
    let mut stopped = false;

    while let Some(chunk) =
        read_next_chunk(resp, cancelled, chunk_timeout, stream_timeout_msg).await?
    {
        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > max_stream_bytes {
            return Err(DraftStreamError::Message(
                "AI response exceeds the output limit.".to_owned(),
            ));
        }
        raw_buf.extend_from_slice(&chunk);

        let mut consumed = 0usize;
        while let Some(rel_pos) = raw_buf[consumed..].iter().position(|&b| b == b'\n') {
            let end = consumed + rel_pos;
            let line_bytes = &raw_buf[consumed..end];
            let trimmed = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);
            let line = std::str::from_utf8(trimmed)
                .map_err(|_| DraftStreamError::Message(invalid_utf8_msg.to_owned()))?;
            consumed = end + 1;
            if on_line(line)? {
                stopped = true;
                break;
            }
        }
        if consumed > 0 {
            raw_buf.drain(..consumed);
        }
        if stopped {
            break;
        }
    }

    if !stopped && !raw_buf.is_empty() && !cancelled.load(Ordering::Acquire) {
        if raw_buf.last() == Some(&b'\r') {
            raw_buf.pop();
        }
        let line = String::from_utf8(raw_buf)
            .map_err(|_| DraftStreamError::Message(invalid_utf8_msg.to_owned()))?;
        let _ = on_line(&line)?;
    }
    Ok(())
}

async fn stream_chat_completions_sse<F>(
    resp: &mut reqwest::Response,
    cancelled: &AtomicBool,
    max_stream_bytes: usize,
    chunk_timeout: Duration,
    stream_timeout_msg: &str,
    on_chunk: &mut F,
) -> Result<AiCompletionMeta, DraftStreamError>
where
    F: FnMut(&str),
{
    let mut finish_reason = None;
    stream_sse_lines(
        resp,
        cancelled,
        max_stream_bytes,
        chunk_timeout,
        stream_timeout_msg,
        "AI response stream contained invalid UTF-8.",
        |line| handle_chat_completions_sse_line(line, &mut finish_reason, on_chunk),
    )
    .await?;
    Ok(AiCompletionMeta { finish_reason })
}

fn process_chat_completions_sse_buffer<F>(
    bytes: &[u8],
    on_chunk: &mut F,
) -> Result<Option<String>, DraftStreamError>
where
    F: FnMut(&str),
{
    let text = std::str::from_utf8(bytes).map_err(|_| {
        DraftStreamError::Message("AI response stream contained invalid UTF-8.".to_owned())
    })?;
    let mut finish_reason = None;
    for line in text.lines() {
        if handle_chat_completions_sse_line(line, &mut finish_reason, on_chunk)? {
            break;
        }
    }
    Ok(finish_reason)
}

fn handle_chat_completions_sse_line<F>(
    line: &str,
    finish_reason: &mut Option<String>,
    on_chunk: &mut F,
) -> Result<bool, DraftStreamError>
where
    F: FnMut(&str),
{
    let trimmed = line.trim();
    let Some(raw_data) = trimmed.strip_prefix("data:") else {
        return Ok(false);
    };
    let data = raw_data.trim();
    if data.is_empty() {
        return Ok(false);
    }
    if data == "[DONE]" {
        return Ok(true);
    }
    let Ok(parsed) = serde_json::from_str::<Value>(data) else {
        return Ok(false);
    };
    if let Some(err_msg) = extract_error_value_message(parsed.get("error")) {
        return Err(DraftStreamError::Message(err_msg));
    }
    if let Some(choice0) = parsed.get("choices").and_then(|c| c.get(0)) {
        if let Some(reason) = choice0.get("finish_reason").and_then(Value::as_str) {
            *finish_reason = Some(reason.to_owned());
        }
        if let Some(delta) = choice0.get("delta") {
            let piece = extract_delta_text(delta);
            if !piece.is_empty() {
                on_chunk(&piece);
            }
        }
    }
    Ok(false)
}

async fn stream_chatgpt_responses_sse<F>(
    resp: &mut reqwest::Response,
    cancelled: &AtomicBool,
    http_status: u16,
    max_stream_bytes: usize,
    chunk_timeout: Duration,
    stream_timeout_msg: &str,
    on_chunk: &mut F,
) -> Result<(), DraftStreamError>
where
    F: FnMut(&str),
{
    let mut event_data_lines: Vec<String> = Vec::new();
    let mut completed = false;

    stream_sse_lines(
        resp,
        cancelled,
        max_stream_bytes,
        chunk_timeout,
        stream_timeout_msg,
        "ChatGPT returned invalid UTF-8 in stream.",
        |line| {
            if line.is_empty() {
                if !event_data_lines.is_empty() {
                    let frame_data = event_data_lines.join("\n");
                    event_data_lines.clear();
                    if handle_chatgpt_sse_event(&frame_data, http_status, on_chunk)? {
                        completed = true;
                        return Ok(true);
                    }
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                event_data_lines.push(rest.trim_start().to_owned());
            }
            Ok(false)
        },
    )
    .await?;

    if !completed && !cancelled.load(Ordering::Acquire) && !event_data_lines.is_empty() {
        let frame_data = event_data_lines.join("\n");
        if handle_chatgpt_sse_event(&frame_data, http_status, on_chunk)? {
            completed = true;
        }
    }

    if cancelled.load(Ordering::Acquire) {
        return Err(DraftStreamError::Cancelled);
    }
    if !completed {
        return Err(DraftStreamError::Message(
            "ChatGPT stream ended without a completed response. Retry when ready.".to_owned(),
        ));
    }
    Ok(())
}

fn handle_chatgpt_sse_event<F>(
    frame_data: &str,
    http_status: u16,
    on_chunk: &mut F,
) -> Result<bool, DraftStreamError>
where
    F: FnMut(&str),
{
    let data = frame_data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(false);
    }
    let payload: Value = serde_json::from_str(data).map_err(|_| {
        DraftStreamError::Message("ChatGPT returned a malformed stream event.".to_owned())
    })?;
    match payload["type"].as_str() {
        Some("response.output_text.delta") => {
            if let Some(delta) = payload["delta"].as_str().filter(|s| !s.is_empty()) {
                on_chunk(delta);
            }
            Ok(false)
        }
        Some("response.refusal.delta") => Err(DraftStreamError::Message(
            "ChatGPT declined this request.".to_owned(),
        )),
        Some("response.incomplete") => Err(DraftStreamError::Message(
            "ChatGPT response was incomplete. Retry when ready.".to_owned(),
        )),
        Some("response.failed" | "error") => {
            let source = payload.get("response").unwrap_or(&payload);
            let msg = format_chatgpt_payload_error(source, http_status);
            Err(DraftStreamError::Message(msg))
        }
        Some("response.completed") => {
            if let Some(status) = payload
                .get("response")
                .and_then(|r| r.get("status"))
                .and_then(Value::as_str)
            {
                if status != "completed" {
                    return Err(DraftStreamError::Message(
                        "ChatGPT response did not complete successfully.".to_owned(),
                    ));
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn extract_delta_text(delta: &Value) -> String {
    let mut out = extract_message_content(delta.get("content"));
    if out.is_empty() {
        if let Some(text) = delta.get("text").and_then(Value::as_str) {
            out.push_str(text);
        }
    }
    out
}

fn extract_message_content(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    if let Some(parts) = content.as_array() {
        let mut out = String::new();
        for part in parts {
            if let Some(s) = part.as_str() {
                out.push_str(s);
            } else if let Some(s) = part.get("text").and_then(Value::as_str) {
                out.push_str(s);
            }
        }
        return out;
    }
    String::new()
}

fn extract_json_completion_response(
    bytes: &[u8],
) -> Result<(String, Option<String>), DraftStreamError> {
    let payload: Value = serde_json::from_slice(bytes).map_err(|_| {
        DraftStreamError::Message("AI returned an invalid JSON response.".to_owned())
    })?;
    if let Some(err_msg) = extract_error_value_message(payload.get("error")) {
        return Err(DraftStreamError::Message(err_msg));
    }
    let choice0 = payload.get("choices").and_then(|c| c.get(0));
    let finish_reason = choice0
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let message_content = choice0
        .and_then(|c| c.get("message"))
        .map(|m| extract_message_content(m.get("content")))
        .unwrap_or_default();
    if !message_content.is_empty() {
        return Ok((message_content, finish_reason));
    }
    if let Some(output_text) = payload.get("output_text").and_then(Value::as_str) {
        return Ok((output_text.to_owned(), finish_reason));
    }
    if let Some(text) = choice0.and_then(|c| c.get("text")).and_then(Value::as_str) {
        return Ok((text.to_owned(), finish_reason));
    }
    Ok((String::new(), finish_reason))
}

pub(crate) fn extract_json_value(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Ok(val);
    }
    if let Some(stripped) = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```JSON"))
        .or_else(|| trimmed.strip_prefix("```"))
    {
        if let Some((inner, _)) = stripped.rsplit_once("```") {
            if let Ok(val) = serde_json::from_str::<Value>(inner.trim()) {
                return Ok(val);
            }
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            if let Ok(val) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                return Ok(val);
            }
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('['), trimmed.rfind(']')) {
        if start < end {
            if let Ok(val) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                return Ok(val);
            }
        }
    }
    Err("The model did not return valid JSON.".to_owned())
}

fn extract_error_value_message(err_val: Option<&Value>) -> Option<String> {
    let val = err_val?;
    if val.is_null() {
        return None;
    }
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    if let Some(msg) = val
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(msg.to_owned());
    }
    Some("AI provider returned an error.".to_owned())
}

fn format_api_http_error(status: u16, body: &[u8]) -> String {
    if let Ok(val) = serde_json::from_slice::<Value>(body) {
        if let Some(msg) = extract_error_value_message(val.get("error")) {
            return format!("HTTP {status}: {msg}");
        }
    }
    let text = String::from_utf8_lossy(body);
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        format!("AI request failed (HTTP {status}).")
    } else {
        let snippet: String = collapsed.chars().take(180).collect();
        format!("HTTP {status}: {snippet}")
    }
}

fn format_chatgpt_http_error(status: u16, body: &[u8]) -> String {
    if let Ok(payload) = serde_json::from_slice::<Value>(body) {
        return format_chatgpt_payload_error(&payload, status);
    }
    chatgpt_status_message(status, "")
}

fn format_chatgpt_payload_error(payload: &Value, status: u16) -> String {
    let source = payload.get("error").unwrap_or(payload);
    let raw_code = source
        .as_str()
        .or_else(|| source.get("code").and_then(Value::as_str))
        .unwrap_or("");
    let code = if !raw_code.is_empty()
        && raw_code.len() <= 100
        && raw_code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        raw_code
    } else {
        ""
    };
    chatgpt_status_message(status, code)
}

fn chatgpt_status_message(status: u16, code: &str) -> String {
    let base = match code {
        "subscription_sharing_usage_limit_exceeded" => {
            "ChatGPT usage limit reached. Open Manage usage in ChatGPT settings."
        }
        "subscription_sharing_usage_unavailable" => {
            "ChatGPT usage availability is temporarily unavailable. Retry later."
        }
        "subscription_sharing_user_unavailable" => {
            "ChatGPT account or workspace is temporarily unavailable. Retry later."
        }
        "subscription_sharing_user_not_eligible" => {
            "This ChatGPT account or workspace is not eligible for plan usage."
        }
        "subscription_sharing_unsupported_capability" => {
            "ChatGPT does not support this model or capability. Choose another model in AI settings."
        }
        "subscription_sharing_route_not_supported" => {
            "ChatGPT plan usage does not support this request route."
        }
        "subscription_sharing_invalid_user" => {
            "ChatGPT could not validate this account. Sign in again in AI settings."
        }
        "chatpass_v2_scope_not_authorized" => {
            "ChatGPT plan permission is missing. Sign in again in AI settings."
        }
        "chatpass_v2_invalid_authorization_context" => {
            "ChatGPT plan authorization was not accepted. Check your connection in AI settings."
        }
        _ => match status {
            401 => "ChatGPT did not accept the credentials. Sign in again in AI settings.",
            403 => "ChatGPT policy or permission prevents this request.",
            429 => "ChatGPT is rate limited. Retry later.",
            503 => "ChatGPT routing is temporarily unavailable. Retry later.",
            _ => "ChatGPT could not complete the request. Retry or check the connection.",
        },
    };
    let mut out = base.to_owned();
    if !code.is_empty() {
        out.push_str(&format!(" ({code})"));
    }
    if status != 0 {
        out.push_str(&format!(" [HTTP {status}]"));
    }
    out
}

fn classify_reqwest_failure(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        return "AI request timed out. Check your connection and try again.".to_owned();
    }
    if err.is_redirect() {
        return "AI endpoint attempted an unsupported redirect.".to_owned();
    }
    if err.is_connect() {
        return "Could not connect to the AI provider. Check your network or AI settings."
            .to_owned();
    }
    "AI request failed. Check your connection and try again.".to_owned()
}

pub(crate) fn sanitize_error_message(message: &str, secret: Option<&str>) -> String {
    let mut cleaned = message.replace(['\r', '\n', '\t'], " ");
    if let Some(secret) = secret.filter(|s| !s.is_empty()) {
        cleaned = cleaned.replace(secret, "[redacted]");
    }
    let redacted_tokens: Vec<String> = cleaned
        .split_whitespace()
        .map(|tok| {
            if tok.starts_with("sk-")
                || tok.starts_with("xai-")
                || tok.starts_with("eyJ")
                || tok.len() > 48
            {
                "[redacted]".to_owned()
            } else {
                tok.to_owned()
            }
        })
        .collect();
    let joined = redacted_tokens.join(" ");
    let clipped: String = joined.chars().take(240).collect();
    if clipped.is_empty() {
        "AI draft generation failed.".to_owned()
    } else {
        clipped
    }
}

fn resolve_ai_dir<E: PlatformEffects>(core: &LiveCore<E>) -> PathBuf {
    #[cfg(not(test))]
    if let Some(dir) = std::env::var_os("MORROW_AI_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    core.directory.clone()
}

pub(crate) fn resolve_draft_backend<E: PlatformEffects>(
    core: &LiveCore<E>,
    env: &EnvOverrides,
) -> Result<DraftBackend, String> {
    let ai_dir = resolve_ai_dir(core);
    let ai_json = read_ai_json_nofollow(&ai_dir.join("ai.json"))?;
    let auth_mode = if ai_json.get("authMode").and_then(Value::as_str) == Some("chatgpt") {
        "chatgpt"
    } else {
        "api_key"
    };

    if auth_mode == "chatgpt" {
        let raw_creds = core
            .with_effects(|effects| effects.read_secret(CHATGPT_SECRET))
            .map_err(|_| KEYCHAIN_LOCKED_MSG.to_owned())?;
        let Some(raw) = raw_creds else {
            return Err("Continue with ChatGPT in AI settings to connect your account.".to_owned());
        };
        let creds: Value = serde_json::from_str(&raw).map_err(|_| {
            "ChatGPT credentials are locked or damaged. Unlock secure storage and retry.".to_owned()
        })?;
        if creds["version"].as_i64() != Some(1) || !creds["registrations"].is_array() {
            return Err(
                "ChatGPT credentials are locked or damaged. Unlock secure storage and retry."
                    .to_owned(),
            );
        }
        let active_id = creds["activeId"].as_str().unwrap_or("");
        let regs = creds["registrations"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let Some(active) = regs
            .iter()
            .find(|r| !active_id.is_empty() && r["id"].as_str() == Some(active_id))
        else {
            return Err("Continue with ChatGPT in AI settings to connect your account.".to_owned());
        };
        if active["connected"] != true {
            return Err("Continue with ChatGPT in AI settings to connect your account.".to_owned());
        }
        let has_plan_scopes = active["scopes"].as_array().is_some_and(|scopes| {
            scopes.iter().any(|s| s == "resource.invoke")
                && scopes.iter().any(|s| s == "chatgpt.tokens.use.direct")
        });
        if !has_plan_scopes {
            return Err(
                "ChatGPT plan permission is missing. Enable plan usage by signing in again."
                    .to_owned(),
            );
        }
        let access_token = active["accessToken"]
            .as_str()
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if access_token.is_empty() || is_chatgpt_token_expired(active.get("expiresAt")) {
            return Err(
                "Your ChatGPT session expired. Reconnect ChatGPT in Morrow Mail → AI Setup."
                    .to_owned(),
            );
        }
        let model = ai_json["chatgptModel"]
            .as_str()
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if model.is_empty() {
            return Err(
                "Fetch ChatGPT models in AI settings and choose one available to this account."
                    .to_owned(),
            );
        }
        #[cfg(test)]
        let url = ai_json["chatgptEndpoint"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(CHATGPT_RESPONSES_URL)
            .to_owned();
        #[cfg(not(test))]
        let url = CHATGPT_RESPONSES_URL.to_owned();
        validate_ai_url(&url)?;
        return Ok(DraftBackend::ChatGpt {
            url,
            model,
            access_token,
        });
    }

    let api_key = resolve_api_key(core, env, &ai_json)?;
    if api_key.is_empty() {
        return Err("Add an API key in Morrow Mail → AI Setup.".to_owned());
    }

    let model = ai_json
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| env.model.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or(DEFAULT_MODEL)
        .to_owned();

    let base_url = ai_json
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env.base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(DEFAULT_BASE_URL);
    let url = build_completions_url(base_url)?;

    Ok(DraftBackend::ApiKey {
        url,
        model,
        api_key,
    })
}

fn resolve_api_key<E: PlatformEffects>(
    core: &LiveCore<E>,
    env: &EnvOverrides,
    ai_json: &Value,
) -> Result<String, String> {
    if let Some(raw) = core
        .with_effects(|effects| effects.read_secret(API_KEY_SECRET))
        .map_err(|_| KEYCHAIN_LOCKED_MSG.to_owned())?
    {
        if let Some(key) = parse_api_key_secret(&raw, true) {
            return Ok(key);
        }
    }

    if let Some(raw) = core
        .with_effects(|effects| effects.read_secret(LEGACY_API_KEY_SECRET))
        .map_err(|_| KEYCHAIN_LOCKED_MSG.to_owned())?
    {
        if let Some(key) = parse_api_key_secret(&raw, false) {
            return Ok(key);
        }
    }

    if let Some(raw) = core
        .with_effects(|effects| effects.read_secret("ai:apiKey"))
        .map_err(|_| KEYCHAIN_LOCKED_MSG.to_owned())?
    {
        if let Some(key) = parse_api_key_secret(&raw, true) {
            return Ok(key);
        }
    }

    if let Some(key) = ai_json
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(key.to_owned());
    }

    Ok(env
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_owned())
}

fn parse_api_key_secret(raw: &str, allow_plain_string: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        if let Some(key) = parsed
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(key.to_owned());
        }
        if let Some(key) = parsed
            .as_str()
            .map(str::trim)
            .filter(|_| allow_plain_string)
            .filter(|s| !s.is_empty())
        {
            return Some(key.to_owned());
        }
        return None;
    }
    if allow_plain_string && !trimmed.starts_with('{') {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn is_chatgpt_token_expired(expires_at: Option<&Value>) -> bool {
    let Some(val) = expires_at else {
        return false;
    };
    if val.is_null() {
        return false;
    }
    let now_ms = now_epoch_ms();
    if let Some(n) = val.as_f64() {
        if !n.is_finite() || n <= 0.0 {
            return true;
        }
        let exp_ms = if n < 10_000_000_000.0 && n > 100_000_000.0 {
            n * 1000.0
        } else {
            n
        };
        return exp_ms <= now_ms as f64;
    }
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(ts) = s.parse::<Timestamp>() {
            return i128::from(ts.as_millisecond()) <= i128::from(now_ms);
        }
    }
    false
}

fn build_completions_url(base_url: &str) -> Result<String, String> {
    let mut base = base_url.trim().trim_end_matches('/').to_owned();
    if base.is_empty() {
        return Err("Base URL is required in Morrow Mail → AI Setup.".to_owned());
    }
    if !base.ends_with("/chat/completions") {
        base.push_str("/chat/completions");
    }
    validate_ai_url(&base)?;
    Ok(base)
}

fn validate_ai_url(raw: &str) -> Result<(), String> {
    let parsed = Url::parse(raw).map_err(|_| "Invalid AI endpoint URL.".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some_and(|p| !p.is_empty())
        || parsed.fragment().is_some_and(|f| !f.is_empty())
    {
        return Err(
            "Use an HTTP(S) AI endpoint without embedded login credentials or a fragment."
                .to_owned(),
        );
    }
    Ok(())
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn check_regular_single_link(meta: &fs::Metadata) -> Result<(), String> {
    if is_reparse_or_symlink(meta) || !meta.is_file() {
        return Err("Refusing to read a non-regular AI configuration file.".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err("Refusing to read a hard-linked AI configuration file.".to_owned());
        }
    }
    Ok(())
}

fn apply_nofollow_flags(opts: &mut OpenOptions) {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0100);
    }
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o400000);
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o100000);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let _ = opts;
}

fn read_ai_json_nofollow(path: &Path) -> Result<Value, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Configuration path is missing a parent directory.".to_owned())?;
    let pmeta = fs::symlink_metadata(parent)
        .map_err(|_| "Configuration directory is unavailable.".to_owned())?;
    if is_reparse_or_symlink(&pmeta) || !pmeta.is_dir() {
        return Err("Refusing a symbolic link configuration directory.".to_owned());
    }

    let lmeta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => return Err("Could not inspect ai.json configuration file.".to_owned()),
    };
    check_regular_single_link(&lmeta)?;
    if lmeta.len() > MAX_AI_JSON_BYTES {
        return Err("AI configuration file exceeds size limit.".to_owned());
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    apply_nofollow_flags(&mut opts);
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => return Err("Refusing to open unsafe ai.json configuration file.".to_owned()),
    };
    let fmeta = file
        .metadata()
        .map_err(|_| "Could not inspect opened ai.json configuration file.".to_owned())?;
    check_regular_single_link(&fmeta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return Err("Refusing changed ai.json configuration file.".to_owned());
        }
    }
    if fmeta.len() > MAX_AI_JSON_BYTES {
        return Err("AI configuration file exceeds size limit.".to_owned());
    }

    let mut raw = Vec::new();
    file.take(MAX_AI_JSON_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "Could not read ai.json configuration file.".to_owned())?;
    if (raw.len() as u64) > MAX_AI_JSON_BYTES {
        return Err("AI configuration file exceeds size limit.".to_owned());
    }
    serde_json::from_slice::<Value>(&raw)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| "Saved AI settings file is invalid JSON.".to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Read as _, Write as _},
        net::{SocketAddr, TcpListener},
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc, Arc, Weak,
        },
        thread,
        time::{Duration, Instant},
    };

    use morrow_ipc_dispatcher::{session::WindowKey, Window};
    use morrow_secrets_store::SecretStore as _;
    use serde_json::{json, Value};

    use super::super::{
        is_allowed_readable_file, ClipboardOutput, ExternalUrlOutput, LiveCore,
        MemorySandboxSecrets, PlatformEffects,
    };

    #[derive(Default)]
    struct DraftTestEffects {
        secrets: MemorySandboxSecrets,
        external_urls: Vec<String>,
    }

    impl PlatformEffects for DraftTestEffects {
        fn platform_tag(&self) -> &'static str {
            "darwin"
        }

        fn update_nonce_prefix(&self) -> &'static str {
            "draft-test"
        }

        fn manual_update_message(&self) -> &'static str {
            "Manual update"
        }

        fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
            Ok(ClipboardOutput::InMemory)
        }

        fn smoke_clipboard_text(&self) -> Option<&str> {
            None
        }

        fn open_external_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
            self.external_urls.push(url.to_owned());
            Ok(ExternalUrlOutput::Recorded)
        }

        fn smoke_external_urls(&self) -> &[String] {
            &self.external_urls
        }

        fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
            fs::canonicalize(directory)
        }

        fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
            if !is_allowed_readable_file(filename) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid profile file",
                ));
            }
            OpenOptions::new().read(true).open(directory.join(filename))
        }

        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            self.secrets.get_raw(account)
        }

        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            self.secrets.set_raw(account, secret_json)
        }

        fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
            self.secrets.delete_raw(account)
        }

        fn secrets_service(&self) -> &str {
            self.secrets.service()
        }

        fn secrets_status(&self) -> Value {
            json!({ "mode": "memory", "sandboxed": true })
        }
    }

    fn temp_profile() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("morrow-adw-test-")
            .tempdir()
            .unwrap()
    }

    fn subscribe_draft_events(core: &LiveCore<DraftTestEffects>, key: WindowKey) {
        let res = core.reply_for_key(
            key,
            &json!({ "operation": "subscribe", "channel": "aiDraftWrite:event" }),
        );
        assert!(
            res["value"]["subscriptionId"].is_number(),
            "subscribe failed for {key:?}: {res}"
        );
    }

    fn collect_events_until<F>(
        core: &LiveCore<DraftTestEffects>,
        key: WindowKey,
        timeout: Duration,
        mut done: F,
    ) -> Vec<Value>
    where
        F: FnMut(&[Value]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut collected = Vec::new();
        while Instant::now() < deadline {
            for (ev_key, batch) in core.drain_all_events() {
                if ev_key == key {
                    collected.extend(batch);
                }
            }
            if done(&collected) {
                return collected;
            }
            thread::sleep(Duration::from_millis(10));
        }
        collected
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> (String, String) {
        stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        let header_end;
        loop {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "unexpected EOF reading request headers");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let content_len = headers
            .lines()
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                if name.trim().eq_ignore_ascii_case("content-length") {
                    val.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "unexpected EOF reading request body");
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned();
        (headers, body)
    }

    #[test]
    fn unconfigured_ai_unlocks_originating_compose_window_only_and_enforces_window_gates() {
        let dir = temp_profile();
        let core = LiveCore::new(dir.path().to_owned(), DraftTestEffects::default()).unwrap();
        core.enable_live_draft_worker();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_ref = Arc::clone(&wakes);
        core.set_event_wake(move || {
            wakes_ref.fetch_add(1, Ordering::SeqCst);
        });

        let compose_key = WindowKey::Compose(7);
        subscribe_draft_events(&core, WindowKey::Main);
        subscribe_draft_events(&core, compose_key);

        // Non-Main/Compose windows must reject aiDraftWrite:start and aiDraftWrite:cancel.
        assert_eq!(
            core.reply(
                Window::Reader,
                &json!({ "channel": "aiDraftWrite:start", "payload": { "reqId": "x", "body": { "mode": "custom", "user_prompt": "hi" } } })
            )["error"],
            "Reader is closed"
        );
        core.with_state(|s| {
            s.reader_seed = Some(json!({ "accountId": "a1", "messageId": "m1" }));
        });
        assert_eq!(
            core.reply(
                Window::Reader,
                &json!({ "channel": "aiDraftWrite:start", "payload": { "reqId": "x", "body": { "mode": "custom", "user_prompt": "hi" } } })
            )["error"],
            "Unsupported channel"
        );
        core.close_reader();
        assert_eq!(
            core.reply(
                Window::Translate,
                &json!({ "channel": "aiDraftWrite:start", "payload": { "reqId": "x", "body": { "mode": "custom", "user_prompt": "hi" } } })
            )["error"],
            "Unsupported channel"
        );
        assert_eq!(
            core.reply(
                Window::AiSetup,
                &json!({ "channel": "aiDraftWrite:cancel", "payload": { "reqId": "x" } })
            )["error"],
            "Unsupported channel"
        );
        assert_eq!(
            core.reply(
                Window::ReceiptPdf,
                &json!({ "channel": "aiDraftWrite:start", "payload": { "reqId": "x", "body": { "mode": "custom", "user_prompt": "hi" } } })
            )["error"],
            "PDF preview is closed"
        );
        assert_eq!(core.start_receipt_preview(10)["value"]["id"], 1);
        assert_eq!(
            core.reply(
                Window::ReceiptPdf,
                &json!({ "channel": "aiDraftWrite:start", "payload": { "reqId": "x", "body": { "mode": "custom", "user_prompt": "hi" } } })
            )["error"],
            "Unsupported channel"
        );
        core.cancel_receipt_preview();

        let start = core.reply_for_key(
            compose_key,
            &json!({
                "channel": "aiDraftWrite:start",
                "payload": {
                    "reqId": "draft-unconfigured",
                    "body": { "mode": "custom", "user_prompt": "Write a brief update" }
                }
            }),
        );
        assert_eq!(start["value"]["success"], true, "{start}");

        let events = collect_events_until(&core, compose_key, Duration::from_secs(3), |evs| {
            evs.iter().any(|e| e["payload"]["type"] == "error")
        });
        assert_eq!(events.len(), 1, "expected 1 error event: {events:?}");
        assert_eq!(events[0]["channel"], "aiDraftWrite:event");
        assert_eq!(events[0]["payload"]["reqId"], "draft-unconfigured");
        assert_eq!(events[0]["payload"]["type"], "error");
        let err_msg = events[0]["payload"]["message"].as_str().unwrap_or("");
        assert!(
            err_msg.contains("AI Setup"),
            "unexpected unconfigured message: {err_msg}"
        );
        assert!(
            wakes.load(Ordering::SeqCst) >= 1,
            "expected event_wake to fire"
        );
        // Main window must not be polluted by Compose(7)'s draft error.
        let remaining = core.drain_all_events();
        assert!(
            remaining.is_empty(),
            "unexpected other events: {remaining:?}"
        );
        assert!(
            core.with_state(|s| s.active_drafts.is_empty()),
            "active_drafts should be cleared"
        );
    }

    #[test]
    fn loopback_sse_streams_escaped_chunks_with_writing_rules_and_fires_wake() {
        let dir = temp_profile();
        fs::write(
            dir.path().join("brain.json"),
            json!({
                "userRules": [{ "value": "Keep replies concise and warm.", "enabled": true }]
            })
            .to_string(),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "baseUrl": format!("http://{addr}/v1"),
                "model": "gpt-test",
                "authMode": "api_key"
            })
            .to_string(),
        )
        .unwrap();

        let (tx_req, rx_req) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, body) = read_http_request(&mut stream);
            let _ = tx_req.send((headers, body));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            stream
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"Hi <Alice> & \"}}]}\n\n")
                .unwrap();
            stream.flush().unwrap();
            thread::sleep(Duration::from_millis(20));
            stream
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"team\\nLine 2\"}}]}\n\n")
                .unwrap();
            stream.write_all(b"data: [DONE]\n\n").unwrap();
            stream.flush().unwrap();
        });

        let mut effects = DraftTestEffects::default();
        effects
            .write_secret(
                "ai:api_key",
                &json!({ "apiKey": "sk-loopback-secret" }).to_string(),
            )
            .unwrap();
        let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();
        core.enable_live_draft_worker();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_ref = Arc::clone(&wakes);
        core.set_event_wake(move || {
            wakes_ref.fetch_add(1, Ordering::SeqCst);
        });

        let compose_key = WindowKey::Compose(7);
        subscribe_draft_events(&core, WindowKey::Main);
        subscribe_draft_events(&core, compose_key);

        let start = core.reply_for_key(
            compose_key,
            &json!({
                "channel": "aiDraftWrite:start",
                "payload": {
                    "reqId": "draft-sse-1",
                    "body": {
                        "mode": "reply",
                        "user_prompt": "Thank Alice",
                        "originalEmail": {
                            "from": "alice@example.invalid",
                            "subject": "Quarterly check-in",
                            "text_body": "Can we meet tomorrow?"
                        }
                    }
                }
            }),
        );
        assert_eq!(start["value"]["success"], true, "{start}");

        let events = collect_events_until(&core, compose_key, Duration::from_secs(4), |evs| {
            evs.iter().any(|e| e["payload"]["type"] == "done")
        });
        server.join().unwrap();

        let (req_headers, req_body) = rx_req.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(req_headers
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-loopback-secret"));
        let req_json: Value = serde_json::from_str(&req_body).unwrap();
        let sys_prompt = req_json["messages"][0]["content"].as_str().unwrap_or("");
        assert!(
            sys_prompt.contains("Keep replies concise and warm."),
            "missing brain.json writing rule in system prompt: {sys_prompt}"
        );

        let types: Vec<&str> = events
            .iter()
            .filter_map(|e| e["payload"]["type"].as_str())
            .collect();
        assert_eq!(types, vec!["chunk", "chunk", "done"], "{events:?}");
        assert_eq!(events[0]["payload"]["data"], "Hi &lt;Alice&gt; &amp; ");
        assert_eq!(events[1]["payload"]["data"], "team<br>Line 2");
        assert!(wakes.load(Ordering::SeqCst) >= 3);
        assert!(core.drain_all_events().is_empty());
        assert!(core.with_state(|s| s.active_drafts.is_empty()));
    }

    fn spawn_blocking_sse_server(
        first_chunk: &'static str,
        tail_sse: &'static [u8],
    ) -> (
        SocketAddr,
        mpsc::Sender<()>,
        mpsc::Receiver<()>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx_abort, rx_abort) = mpsc::channel::<()>();
        let (tx_client_closed, rx_client_closed) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            let frame = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{first_chunk}\"}}}}]}}\n\n"
            );
            let _ = stream.write_all(frame.as_bytes());
            let _ = stream.flush();

            let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
            let mut probe = [0u8; 16];
            loop {
                match stream.read(&mut probe) {
                    Ok(0) => {
                        let _ = tx_client_closed.send(());
                        break;
                    }
                    Ok(_) => {}
                    Err(ref e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        if rx_abort.try_recv().is_ok() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = tx_client_closed.send(());
                        break;
                    }
                }
            }

            let _ = rx_abort.recv_timeout(Duration::from_secs(2));
            let _ = stream.write_all(tail_sse);
            let _ = stream.flush();
        });
        (addr, tx_abort, rx_client_closed, handle)
    }

    fn assert_client_aborted_within(
        started: Instant,
        rx_client_closed: &mpsc::Receiver<()>,
        worker_weak: &Weak<AtomicBool>,
        timeout: Duration,
        context: &str,
    ) {
        let remaining = timeout.saturating_sub(started.elapsed());
        assert!(
            rx_client_closed.recv_timeout(remaining).is_ok(),
            "{context}: upstream client connection did not close within {timeout:?}"
        );
        while started.elapsed() < timeout {
            if worker_weak.upgrade().is_none() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("{context}: draft worker did not exit within {timeout:?}");
    }

    #[test]
    fn cancel_and_close_window_abort_stream_and_preserve_smoke_laziness() {
        // 1. Mid-stream aiDraftWrite:cancel stops further chunks and "done" without waiting for upstream EOF.
        let dir = temp_profile();
        let (addr, tx_abort, rx_client_closed, server) = spawn_blocking_sse_server(
            "First piece",
            b"data: {\"choices\":[{\"delta\":{\"content\":\"Should not arrive\"}}]}\n\ndata: [DONE]\n\n",
        );
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "baseUrl": format!("http://{addr}/v1"),
                "model": "gpt-test",
                "authMode": "api_key"
            })
            .to_string(),
        )
        .unwrap();

        let mut effects = DraftTestEffects::default();
        effects
            .write_secret("ai:api_key", "sk-plain-legacy")
            .unwrap();
        let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();
        core.enable_live_draft_worker();
        let compose_key = WindowKey::Compose(7);
        subscribe_draft_events(&core, compose_key);

        let start = core.reply_for_key(
            compose_key,
            &json!({
                "channel": "aiDraftWrite:start",
                "payload": {
                    "reqId": "draft-cancel-1",
                    "body": { "mode": "custom", "user_prompt": "Draft slowly" }
                }
            }),
        );
        assert_eq!(start["value"]["success"], true);

        let first = collect_events_until(&core, compose_key, Duration::from_secs(3), |evs| {
            !evs.is_empty()
        });
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["payload"]["type"], "chunk");
        assert_eq!(first[0]["payload"]["data"], "First piece");

        let cancel_worker = core
            .with_state(|s| {
                s.active_drafts
                    .get("draft-cancel-1")
                    .map(|handle| Arc::downgrade(&handle.cancelled))
            })
            .expect("active draft handle must exist before cancel");

        let cancel_started = Instant::now();
        let cancel_reply = core.reply_for_key(
            compose_key,
            &json!({
                "channel": "aiDraftWrite:cancel",
                "payload": { "reqId": "draft-cancel-1" }
            }),
        );
        assert_eq!(cancel_reply["value"]["cancelled"], true, "{cancel_reply}");
        assert_eq!(
            cancel_reply["events"][0]["payload"]["type"], "error",
            "{cancel_reply}"
        );
        assert_client_aborted_within(
            cancel_started,
            &rx_client_closed,
            &cancel_worker,
            Duration::from_secs(1),
            "aiDraftWrite:cancel",
        );

        let _ = tx_abort.send(());
        server.join().unwrap();
        assert!(core.drain_all_events().is_empty());
        assert!(core.with_state(|s| s.active_drafts.is_empty()));

        // 2. close_window aborts active draft for that Compose window without waiting for upstream EOF.
        let (addr2, tx_abort2, rx_client_closed2, server2) =
            spawn_blocking_sse_server("Chunk before close", b"data: [DONE]\n\n");
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "baseUrl": format!("http://{addr2}/v1"),
                "model": "gpt-test",
                "authMode": "api_key"
            })
            .to_string(),
        )
        .unwrap();

        let close_key = WindowKey::Compose(8);
        subscribe_draft_events(&core, close_key);
        let start2 = core.reply_for_key(
            close_key,
            &json!({
                "channel": "aiDraftWrite:start",
                "payload": {
                    "reqId": "draft-close-win",
                    "body": { "mode": "custom", "user_prompt": "Close test" }
                }
            }),
        );
        assert_eq!(start2["value"]["success"], true);
        let first2 = collect_events_until(&core, close_key, Duration::from_secs(3), |evs| {
            !evs.is_empty()
        });
        assert_eq!(first2.len(), 1);

        let close_worker = core
            .with_state(|s| {
                s.active_drafts
                    .get("draft-close-win")
                    .map(|handle| Arc::downgrade(&handle.cancelled))
            })
            .expect("active draft handle must exist before close_window");

        let close_started = Instant::now();
        assert!(core.close_window(close_key));
        assert_client_aborted_within(
            close_started,
            &rx_client_closed2,
            &close_worker,
            Duration::from_secs(1),
            "close_window",
        );

        let _ = tx_abort2.send(());
        server2.join().unwrap();
        assert!(core.drain_all_events().is_empty());
        assert!(core.with_session(|s| s.document_for(close_key).is_none()));
        assert!(core.with_state(|s| s.active_drafts.is_empty()));

        // 3. --smoke (!live_sqlite) remains lazy with zero network calls and start->cancel parity.
        let smoke_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let smoke_addr = smoke_listener.local_addr().unwrap();
        smoke_listener.set_nonblocking(true).unwrap();
        let smoke_dir = temp_profile();
        fs::write(
            smoke_dir.path().join("ai.json"),
            json!({
                "baseUrl": format!("http://{smoke_addr}/v1"),
                "model": "gpt-test",
                "authMode": "api_key"
            })
            .to_string(),
        )
        .unwrap();
        let mut smoke_effects = DraftTestEffects::default();
        smoke_effects
            .write_secret(
                "ai:api_key",
                &json!({ "apiKey": "sk-smoke-unused" }).to_string(),
            )
            .unwrap();
        let smoke_core = LiveCore::new(smoke_dir.path().to_owned(), smoke_effects).unwrap();
        let smoke_key = WindowKey::Compose(1);
        subscribe_draft_events(&smoke_core, smoke_key);
        let smoke_start = smoke_core.reply_for_key(
            smoke_key,
            &json!({
                "channel": "aiDraftWrite:start",
                "payload": {
                    "reqId": "compose-1",
                    "body": { "mode": "custom", "user_prompt": "Smoke parity" }
                }
            }),
        );
        assert_eq!(smoke_start["value"]["success"], true);
        thread::sleep(Duration::from_millis(40));
        assert!(
            matches!(smoke_listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "smoke mode must not make network connections"
        );
        let smoke_cancel = smoke_core.reply_for_key(
            smoke_key,
            &json!({
                "channel": "aiDraftWrite:cancel",
                "payload": { "reqId": "compose-1" }
            }),
        );
        assert_eq!(smoke_cancel["value"]["cancelled"], true, "{smoke_cancel}");
        assert_eq!(smoke_cancel["events"][0]["payload"]["type"], "error");
    }

    #[test]
    fn chatgpt_and_http_500_or_empty_draft_always_unlock_with_error() {
        let dir = temp_profile();
        let compose_key = WindowKey::Compose(9);

        // 4a. ChatGPT mode missing credentials unlocks with error.
        fs::write(
            dir.path().join("ai.json"),
            json!({ "authMode": "chatgpt", "chatgptModel": "gpt-5" }).to_string(),
        )
        .unwrap();
        let core_missing =
            LiveCore::new(dir.path().to_owned(), DraftTestEffects::default()).unwrap();
        core_missing.enable_live_draft_worker();
        subscribe_draft_events(&core_missing, compose_key);
        assert_eq!(
            core_missing.reply_for_key(
                compose_key,
                &json!({
                    "channel": "aiDraftWrite:start",
                    "payload": { "reqId": "cg-missing", "body": { "mode": "custom", "user_prompt": "Hello" } }
                })
            )["value"]["success"],
            true
        );
        let evs = collect_events_until(&core_missing, compose_key, Duration::from_secs(3), |e| {
            e.iter().any(|x| x["payload"]["type"] == "error")
        });
        assert_eq!(evs.len(), 1);
        assert!(evs[0]["payload"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("ChatGPT"));
        assert!(core_missing.with_state(|s| s.active_drafts.is_empty()));

        // 4b. ChatGPT expired token unlocks with error and never leaks token.
        let mut exp_effects = DraftTestEffects::default();
        exp_effects
            .write_secret(
                "ai:chatgpt_credentials",
                &json!({
                    "version": 1,
                    "hostId": "urn:uuid:test",
                    "activeId": "acc-1",
                    "registrations": [{
                        "id": "acc-1",
                        "connected": true,
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "accessToken": "chatgpt-secret-token-xyz",
                        "expiresAt": 1
                    }]
                })
                .to_string(),
            )
            .unwrap();
        let core_expired = LiveCore::new(dir.path().to_owned(), exp_effects).unwrap();
        core_expired.enable_live_draft_worker();
        subscribe_draft_events(&core_expired, compose_key);
        assert_eq!(
            core_expired.reply_for_key(
                compose_key,
                &json!({
                    "channel": "aiDraftWrite:start",
                    "payload": { "reqId": "cg-expired", "body": { "mode": "custom", "user_prompt": "Hello" } }
                })
            )["value"]["success"],
            true
        );
        let evs_exp =
            collect_events_until(&core_expired, compose_key, Duration::from_secs(3), |e| {
                e.iter().any(|x| x["payload"]["type"] == "error")
            });
        assert_eq!(evs_exp.len(), 1);
        let exp_msg = evs_exp[0]["payload"]["message"].as_str().unwrap_or("");
        assert!(exp_msg.contains("expired"), "{exp_msg}");
        assert!(!exp_msg.contains("chatgpt-secret-token-xyz"));

        // 4c. ChatGPT /v1/responses loopback SSE streaming works end-to-end.
        let cg_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cg_addr = cg_listener.local_addr().unwrap();
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "authMode": "chatgpt",
                "chatgptModel": "gpt-5",
                "chatgptEndpoint": format!("http://{cg_addr}/v1/responses")
            })
            .to_string(),
        )
        .unwrap();
        let cg_server = thread::spawn(move || {
            let (mut stream, _) = cg_listener.accept().unwrap();
            let (_h, body) = read_http_request(&mut stream);
            let parsed: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(parsed["model"], "gpt-5");
            assert_eq!(parsed["stream"], true);
            assert_eq!(parsed["store"], false);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            stream
                .write_all(
                    b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Plan <ok>\"}\n\n",
                )
                .unwrap();
            stream
                .write_all(
                    b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                )
                .unwrap();
            stream.flush().unwrap();
        });
        let mut ok_cg_effects = DraftTestEffects::default();
        ok_cg_effects
            .write_secret(
                "ai:chatgpt_credentials",
                &json!({
                    "version": 1,
                    "hostId": "urn:uuid:test",
                    "activeId": "acc-1",
                    "registrations": [{
                        "id": "acc-1",
                        "connected": true,
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "accessToken": "chatgpt-live-tok",
                        "expiresAt": 4_102_444_800_000i64
                    }]
                })
                .to_string(),
            )
            .unwrap();
        let core_cg_ok = LiveCore::new(dir.path().to_owned(), ok_cg_effects).unwrap();
        core_cg_ok.enable_live_draft_worker();
        subscribe_draft_events(&core_cg_ok, compose_key);
        assert_eq!(
            core_cg_ok.reply_for_key(
                compose_key,
                &json!({
                    "channel": "aiDraftWrite:start",
                    "payload": { "reqId": "cg-ok", "body": { "mode": "custom", "user_prompt": "Hello" } }
                })
            )["value"]["success"],
            true
        );
        let evs_cg = collect_events_until(&core_cg_ok, compose_key, Duration::from_secs(3), |e| {
            e.iter().any(|x| x["payload"]["type"] == "done")
        });
        cg_server.join().unwrap();
        assert_eq!(evs_cg.len(), 2, "{evs_cg:?}");
        assert_eq!(evs_cg[0]["payload"]["data"], "Plan &lt;ok&gt;");
        assert_eq!(evs_cg[1]["payload"]["type"], "done");

        // 4d. HTTP 500 and empty SSE output both emit error and unlock.
        let err_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let err_addr = err_listener.local_addr().unwrap();
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "baseUrl": format!("http://{err_addr}/v1"),
                "model": "gpt-test",
                "authMode": "api_key"
            })
            .to_string(),
        )
        .unwrap();
        let err_server = thread::spawn(move || {
            let (mut s1, _) = err_listener.accept().unwrap();
            let _ = read_http_request(&mut s1);
            let body = br#"{"error":{"message":"upstream failed sk-leak-check"}}"#;
            let hdr = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            s1.write_all(hdr.as_bytes()).unwrap();
            s1.write_all(body).unwrap();
            s1.flush().unwrap();

            let (mut s2, _) = err_listener.accept().unwrap();
            let _ = read_http_request(&mut s2);
            s2.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"   \\n\"}}]}\n\ndata: [DONE]\n\n",
            )
            .unwrap();
            s2.flush().unwrap();
        });

        let mut api_effects = DraftTestEffects::default();
        api_effects
            .write_secret(
                "ai:api_key",
                &json!({ "apiKey": "sk-leak-check" }).to_string(),
            )
            .unwrap();
        let core_err = LiveCore::new(dir.path().to_owned(), api_effects).unwrap();
        core_err.enable_live_draft_worker();
        subscribe_draft_events(&core_err, compose_key);

        assert_eq!(
            core_err.reply_for_key(
                compose_key,
                &json!({
                    "channel": "aiDraftWrite:start",
                    "payload": { "reqId": "err-500", "body": { "mode": "custom", "user_prompt": "Test 500" } }
                })
            )["value"]["success"],
            true
        );
        let evs_500 = collect_events_until(&core_err, compose_key, Duration::from_secs(3), |e| {
            e.iter().any(|x| x["payload"]["type"] == "error")
        });
        assert_eq!(evs_500.len(), 1);
        let msg_500 = evs_500[0]["payload"]["message"].as_str().unwrap_or("");
        assert!(msg_500.contains("500"), "{msg_500}");
        assert!(
            !msg_500.contains("sk-leak-check"),
            "secret leaked: {msg_500}"
        );

        assert_eq!(
            core_err.reply_for_key(
                compose_key,
                &json!({
                    "channel": "aiDraftWrite:start",
                    "payload": { "reqId": "err-empty", "body": { "mode": "custom", "user_prompt": "Test empty" } }
                })
            )["value"]["success"],
            true
        );
        let evs_empty = collect_events_until(&core_err, compose_key, Duration::from_secs(3), |e| {
            e.iter().any(|x| x["payload"]["type"] == "error")
        });
        err_server.join().unwrap();
        assert_eq!(evs_empty.len(), 1);
        assert_eq!(
            evs_empty[0]["payload"]["message"],
            "The model returned an empty draft."
        );
        assert!(core_err.with_state(|s| s.active_drafts.is_empty()));
    }

    #[test]
    fn draft_backend_metadata_recognizes_bracketed_ipv6_and_local_hosts() {
        for (url, expected_local, expected_label_host) in [
            (
                "http://[::1]:11434/v1/chat/completions",
                true,
                "[::1]:11434",
            ),
            ("http://[::1]/v1/chat/completions", true, "[::1]"),
            ("http://LOCALHOST:11434/v1", true, "localhost:11434"),
            ("http://127.0.0.1:11434/v1", true, "127.0.0.1:11434"),
            (
                "https://api.example.invalid/v1",
                false,
                "api.example.invalid",
            ),
        ] {
            let backend = super::DraftBackend::ApiKey {
                url: url.to_owned(),
                model: "test-model".to_owned(),
                api_key: String::new(),
            };
            let (_dest, model, label, local) = backend.metadata();
            assert_eq!(model, "test-model");
            assert_eq!(local, expected_local, "wrong local flag for {url}");
            assert_eq!(
                label,
                format!("API / custom endpoint · {expected_label_host}")
            );
        }
    }

    #[test]
    fn r5_a1_resolve_draft_backend_prefers_saved_config_over_env_overrides() {
        let dir = temp_profile();
        let env = super::EnvOverrides {
            base_url: Some("https://env-override.invalid/v1".to_owned()),
            model: Some("env-model".to_owned()),
            api_key: Some("sk-env-override".to_owned()),
        };

        // 1. Saved ai.json + SecretStore win over EnvOverrides in api_key mode.
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "authMode": "api_key",
                "baseUrl": "https://saved.example.invalid/v1",
                "model": "saved-model",
                "apiKey": "sk-file-key"
            })
            .to_string(),
        )
        .unwrap();
        let mut effects = DraftTestEffects::default();
        effects
            .write_secret("ai:api_key", &json!({ "apiKey": "sk-secret-key" }).to_string())
            .unwrap();
        let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();
        match super::resolve_draft_backend(&core, &env).unwrap() {
            super::DraftBackend::ApiKey {
                url,
                model,
                api_key,
            } => {
                assert_eq!(url, "https://saved.example.invalid/v1/chat/completions");
                assert_eq!(model, "saved-model");
                assert_eq!(api_key, "sk-secret-key");
            }
            super::DraftBackend::ChatGpt { .. } => {
                panic!("expected ApiKey backend")
            }
        }

        // 2. When ai.json omits baseUrl/model and SecretStore lacks key, fall back to EnvOverrides.
        fs::write(
            dir.path().join("ai.json"),
            json!({ "authMode": "api_key" }).to_string(),
        )
        .unwrap();
        let core_empty = LiveCore::new(dir.path().to_owned(), DraftTestEffects::default()).unwrap();
        match super::resolve_draft_backend(&core_empty, &env).unwrap() {
            super::DraftBackend::ApiKey {
                url,
                model,
                api_key,
            } => {
                assert_eq!(url, "https://env-override.invalid/v1/chat/completions");
                assert_eq!(model, "env-model");
                assert_eq!(api_key, "sk-env-override");
            }
            super::DraftBackend::ChatGpt { .. } => {
                panic!("expected ApiKey backend")
            }
        }

        // 3. chatgpt mode completely ignores EnvOverrides.
        fs::write(
            dir.path().join("ai.json"),
            json!({
                "authMode": "chatgpt",
                "chatgptModel": "gpt-5.4",
                "chatgptEndpoint": "http://127.0.0.1:1/v1/responses"
            })
            .to_string(),
        )
        .unwrap();
        let mut cg_effects = DraftTestEffects::default();
        cg_effects
            .write_secret(
                "ai:chatgpt_credentials",
                &json!({
                    "version": 1,
                    "hostId": "urn:uuid:test",
                    "activeId": "acc-1",
                    "registrations": [{
                        "id": "acc-1",
                        "connected": true,
                        "scopes": ["resource.invoke", "chatgpt.tokens.use.direct"],
                        "accessToken": "chatgpt-tok",
                        "expiresAt": 4_102_444_800_000i64
                    }]
                })
                .to_string(),
            )
            .unwrap();
        let core_cg = LiveCore::new(dir.path().to_owned(), cg_effects).unwrap();
        match super::resolve_draft_backend(&core_cg, &env).unwrap() {
            super::DraftBackend::ChatGpt {
                url,
                model,
                access_token,
            } => {
                assert_eq!(url, "http://127.0.0.1:1/v1/responses");
                assert_eq!(model, "gpt-5.4");
                assert_eq!(access_token, "chatgpt-tok");
            }
            super::DraftBackend::ApiKey { .. } => {
                panic!("expected ChatGpt backend")
            }
        }
    }

    fn run_stream_sse_lines_case(
        chunks: Vec<Vec<u8>>,
        max_stream_bytes: usize,
        stop_on_line: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            stream.flush().unwrap();
            for chunk in chunks {
                let header = format!("{:x}\r\n", chunk.len());
                if stream.write_all(header.as_bytes()).is_err()
                    || stream.write_all(&chunk).is_err()
                    || stream.write_all(b"\r\n").is_err()
                    || stream.flush().is_err()
                {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut resp = client
                .get(format!("http://{addr}/sse"))
                .send()
                .await
                .unwrap();
            let cancelled = AtomicBool::new(false);
            let mut lines = Vec::new();
            super::stream_sse_lines(
                &mut resp,
                &cancelled,
                max_stream_bytes,
                Duration::from_secs(3),
                "stream timed out",
                "invalid utf8 stream",
                |line| {
                    lines.push(line.to_owned());
                    Ok(stop_on_line == Some(line))
                },
            )
            .await
            .map_err(|err| match err {
                super::DraftStreamError::Cancelled => "cancelled".to_owned(),
                super::DraftStreamError::Message(msg) => msg,
            })?;
            Ok(lines)
        });
        server.join().unwrap();
        result
    }

    #[test]
    fn stream_sse_lines_single_chunk_multi_line_and_early_stop() {
        let payload = b"data: one\n\ndata: two\ndata: [DONE]\ndata: ignored\n".to_vec();
        let lines = run_stream_sse_lines_case(vec![payload], 4096, Some("data: [DONE]")).unwrap();
        assert_eq!(lines, vec!["data: one", "", "data: two", "data: [DONE]"]);
    }

    #[test]
    fn stream_sse_lines_cross_chunk_utf8_and_crlf() {
        // Split 3-byte UTF-8 ('你' = E4 BD A0) and 4-byte emoji ('🚀' = F0 9F 9A 80) across chunks,
        // and split CRLF (\r | \n) across chunk boundaries.
        let line1 = "data: 你好🚀\r\n".as_bytes();
        let split_utf8_a = 8; // inside '你' (after 0xE4, 0xBD)
        let split_utf8_b = 14; // inside '🚀' (after 0xF0, 0x9F)
        let cr_pos = line1.len() - 1; // right before '\n'

        let chunks = vec![
            line1[..split_utf8_a].to_vec(),
            line1[split_utf8_a..split_utf8_b].to_vec(),
            line1[split_utf8_b..cr_pos].to_vec(),
            [&line1[cr_pos..], b"\r\ndata: second\r\r\n"].concat(),
        ];
        let lines = run_stream_sse_lines_case(chunks, 4096, None).unwrap();
        assert_eq!(lines, vec!["data: 你好🚀", "", "data: second\r"]);
    }

    #[test]
    fn stream_sse_lines_eof_residual_without_trailing_newline() {
        let chunks = vec![b"data: first\ndata: tail-no-nl".to_vec()];
        let lines = run_stream_sse_lines_case(chunks, 4096, None).unwrap();
        assert_eq!(lines, vec!["data: first", "data: tail-no-nl"]);

        let chunks_cr = vec![b"data: tail-cr\r".to_vec()];
        let lines_cr = run_stream_sse_lines_case(chunks_cr, 4096, None).unwrap();
        assert_eq!(lines_cr, vec!["data: tail-cr"]);
    }

    #[test]
    fn stream_sse_lines_enforces_max_bytes_and_utf8_error_boundaries() {
        // Exceeding max_stream_bytes returns the output limit error.
        let err_limit =
            run_stream_sse_lines_case(vec![b"data: 1234567890\n".to_vec()], 8, None).unwrap_err();
        assert_eq!(err_limit, "AI response exceeds the output limit.");

        // Invalid UTF-8 in a newline-terminated line returns invalid_utf8_msg.
        let err_line_utf8 =
            run_stream_sse_lines_case(vec![vec![b'a', 0xFF, b'\n']], 4096, None).unwrap_err();
        assert_eq!(err_line_utf8, "invalid utf8 stream");

        // Invalid UTF-8 in EOF residual line returns invalid_utf8_msg.
        let err_eof_utf8 =
            run_stream_sse_lines_case(vec![vec![b'a', 0xFF]], 4096, None).unwrap_err();
        assert_eq!(err_eof_utf8, "invalid utf8 stream");
    }
}
