use crate::store::{now_ms, parse_iso_opt, read_json_or, read_regular_text_bounded, MAX_STORE_BYTES};
use morrow_ipc_dispatcher::{runtime_seam::HttpProfile, spoke::SpokeHost};
use serde_json::{json, Value};
use std::{
    env,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::Duration,
};

pub const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
pub const DEFAULT_MODEL: &str = "grok-4.7";
pub const CONSENT_REQUIRED_CODE: &str = "ai-consent-required";
pub(crate) const CANCELLED_ERR: &str = "ai-request-cancelled";
pub const AUTO_BLOCKED_MSG: &str =
    "Automatic processing is off. Choose Run background AI under Automatic processing in Settings -> AI.";
pub const MANUAL_CONSENT_BLOCKED_MSG: &str =
    "AI data permission is unavailable or revoked. Review AI settings in Settings -> AI.";
const MAX_HTTP_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const AI_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

fn classify_reqwest_error(err: &reqwest::Error) -> String {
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

fn looks_sensitive_error_text(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("<!doctype")
        || lower.contains("<html")
        || lower.contains("authorization:")
        || lower.contains("set-cookie:")
        || lower.contains("cookie:")
        || lower.contains("x-api-key:")
        || lower.contains("proxy-authorization:")
        || lower.contains("stack trace")
        || lower.contains("traceback")
}

fn redact_error_snippet(raw: &str, secret: &str) -> String {
    let mut cleaned = if !secret.is_empty() {
        raw.replace(secret, "[redacted]")
    } else {
        raw.to_owned()
    };
    cleaned = cleaned
        .chars()
        .filter_map(|c| match c {
            '\r' | '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let mut prev_bearer = false;
    let tokens: Vec<String> = cleaned
        .split_whitespace()
        .map(|tok| {
            let trimmed =
                tok.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '('));
            let lower = trimmed.to_ascii_lowercase();
            let redact = prev_bearer
                || trimmed.starts_with("sk-")
                || trimmed.starts_with("xai-")
                || trimmed.starts_with("eyJ")
                || lower.contains("bearer=")
                || lower.contains("token=")
                || lower.contains("access_token=")
                || lower.contains("api_key=")
                || trimmed.len() > 48;
            prev_bearer = lower == "bearer" || lower == "authorization:";
            if redact {
                "[redacted]".to_owned()
            } else {
                tok.to_owned()
            }
        })
        .collect();
    tokens.join(" ").chars().take(160).collect()
}

fn sanitize_chatgpt_error_message(fallback: &str, raw_msg: Option<&str>, secret: &str) -> String {
    let detail = raw_msg
        .map(str::trim)
        .filter(|msg| !msg.is_empty() && !looks_sensitive_error_text(msg))
        .map(|msg| redact_error_snippet(msg, secret))
        .filter(|msg| !msg.is_empty());
    match detail {
        Some(msg) => format!("{fallback} ({msg})").chars().take(240).collect(),
        None => fallback.to_owned(),
    }
}

pub(crate) fn sanitize_ai_http_error(status: u16, body: &[u8], secret: &str) -> String {
    let base = match status {
        400 => "AI provider rejected the request.",
        401 => "AI credentials were not accepted. Check Settings -> AI.",
        403 => "AI provider denied access for this request.",
        404 => "AI endpoint or model was not found. Check Settings -> AI.",
        408 => "AI provider timed out before completing the request.",
        429 => "AI provider rate limit reached. Try again later.",
        500..=599 => "AI provider is temporarily unavailable. Try again later.",
        _ => "AI provider could not complete the request.",
    };
    let detail = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|val| {
            val.pointer("/error/message")
                .or_else(|| val.pointer("/error/code"))
                .or_else(|| val.get("message"))
                .or_else(|| val.get("detail"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .filter(|msg| !msg.trim().is_empty() && !looks_sensitive_error_text(msg))
        .map(|msg| redact_error_snippet(&msg, secret))
        .filter(|msg| !msg.is_empty());

    let out = match detail {
        Some(msg) => format!("{base} ({msg}) [HTTP {status}]"),
        None => format!("{base} [HTTP {status}]"),
    };
    out.chars().take(240).collect()
}

pub(crate) fn shared_ai_runtime_handle() -> Result<&'static tokio::runtime::Handle, String> {
    static AI_RUNTIME_HANDLE: OnceLock<Result<tokio::runtime::Handle, String>> = OnceLock::new();
    AI_RUNTIME_HANDLE
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<Result<tokio::runtime::Handle, String>>(1);
            std::thread::Builder::new()
                .name("morrow-ai-http-reactor".to_owned())
                .spawn(move || {
                    match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => {
                            let handle = rt.handle().clone();
                            if tx.send(Ok(handle)).is_ok() {
                                rt.block_on(std::future::pending::<()>());
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err.to_string()));
                        }
                    }
                })
                .map_err(|err| format!("Failed starting AI HTTP runtime: {err}"))?;
            rx.recv()
                .unwrap_or_else(|_| Err("AI HTTP runtime failed to initialize.".to_owned()))
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub(crate) fn resolve_ai_runtime_handle(
    host: Option<&dyn SpokeHost>,
) -> Result<tokio::runtime::Handle, String> {
    if let Some(shared) = host
        .and_then(SpokeHost::runtime_handle)
        .and_then(|rh| rh.downcast_ref::<tokio::runtime::Handle>().cloned())
    {
        return Ok(shared);
    }
    shared_ai_runtime_handle().cloned()
}

pub(crate) fn run_ai_future_with_handle<F, T>(
    handle: Option<&tokio::runtime::Handle>,
    fut: F,
) -> Result<T, String>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let owned_handle;
    let target = match handle {
        Some(h) => h,
        None => {
            owned_handle = shared_ai_runtime_handle()?.clone();
            &owned_handle
        }
    };
    let (tx, rx) = mpsc::sync_channel(1);
    target.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.recv()
        .map_err(|_| "AI runtime task ended unexpectedly.".to_owned())
}

pub(crate) fn run_ai_future_on_host<F, T>(
    host: Option<&dyn SpokeHost>,
    fut: F,
) -> Result<T, String>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handle = resolve_ai_runtime_handle(host)?;
    run_ai_future_with_handle(Some(&handle), fut)
}

#[allow(dead_code)]
pub(crate) fn run_ai_future<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    run_ai_future_with_handle(None, fut)
}

pub(crate) fn shared_ai_http_client() -> Result<&'static reqwest::Client, String> {
    static AI_HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    AI_HTTP_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub(crate) fn is_https_url(url: &str) -> bool {
    url.trim_start()
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
}

pub(crate) fn resolve_ai_http_client(
    host: Option<&dyn SpokeHost>,
    url: &str,
) -> Result<reqwest::Client, String> {
    if is_https_url(url) {
        if let Some(shared) = host
            .and_then(|h| h.http_client_handle(HttpProfile::StandardNoRedirect))
            .and_then(|ch| {
                ch.downcast_ref::<reqwest::Client>(HttpProfile::StandardNoRedirect)
                    .cloned()
            })
        {
            return Ok(shared);
        }
    }
    shared_ai_http_client().cloned()
}

fn is_cancelled(
    cancel: Option<&Arc<AtomicBool>>,
    extra_cancel: Option<&Arc<AtomicBool>>,
) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Acquire))
        || extra_cancel.is_some_and(|c| c.load(Ordering::Acquire))
}

async fn await_or_cancel<T, F: std::future::Future<Output = T>>(
    fut: F,
    cancel: Option<&Arc<AtomicBool>>,
    extra_cancel: Option<&Arc<AtomicBool>>,
) -> Result<T, String> {
    if cancel.is_none() && extra_cancel.is_none() {
        return Ok(fut.await);
    }
    if is_cancelled(cancel, extra_cancel) {
        return Err(CANCELLED_ERR.to_owned());
    }
    tokio::pin!(fut);
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    loop {
        tokio::select! {
            biased;
            _ = tick.tick() => {
                if is_cancelled(cancel, extra_cancel) {
                    return Err(CANCELLED_ERR.to_owned());
                }
            }
            res = &mut fut => return Ok(res),
        }
    }
}

async fn read_bounded_bytes(mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_HTTP_BYTES as u64)
    {
        return Err("AI response exceeds the output limit.".to_owned());
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| classify_reqwest_error(&e))?
    {
        if out.len().saturating_add(chunk.len()) > MAX_HTTP_BYTES {
            return Err("AI response exceeds the output limit.".to_owned());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct AiConfig {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub auth_mode: String,
    pub chatgpt_model: String,
    #[cfg(test)]
    pub chatgpt_endpoint: String,
}

impl AiConfig {
    pub fn has_key(&self) -> bool {
        self.auth_mode == "chatgpt" || !self.api_key.is_empty()
    }

    pub fn is_configured(&self, host: &dyn SpokeHost) -> bool {
        if self.auth_mode == "chatgpt" {
            !self.active_model().is_empty() && chatgpt_access_token(host).is_ok()
        } else {
            !self.api_key.is_empty()
        }
    }

    pub fn active_model(&self) -> &str {
        if self.auth_mode == "chatgpt" {
            self.chatgpt_model.as_str()
        } else {
            self.model.as_str()
        }
    }

    pub fn completions_url(&self) -> Result<String, String> {
        let base = self.base_url.trim().trim_end_matches('/');
        let raw = if self.auth_mode == "chatgpt" {
            #[cfg(test)]
            {
                if !self.chatgpt_endpoint.is_empty() {
                    self.chatgpt_endpoint.clone()
                } else {
                    "https://api.openai.com/v1/responses".to_owned()
                }
            }
            #[cfg(not(test))]
            {
                "https://api.openai.com/v1/responses".to_owned()
            }
        } else if base.ends_with("/chat/completions") {
            base.to_owned()
        } else {
            format!("{base}/chat/completions")
        };
        let parsed = reqwest::Url::parse(&raw)
            .map_err(|_| "Use an HTTP(S) AI endpoint without embedded credentials.".to_owned())?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err(
                "Use an HTTP(S) AI endpoint without embedded login credentials or a fragment."
                    .into(),
            );
        }
        Ok(parsed.into())
    }
}

pub fn resolve_ai_dir(host: &dyn SpokeHost) -> Option<PathBuf> {
    env::var_os("MORROW_AI_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| host.profile_dir().map(Path::to_path_buf))
}

pub fn resolve_profile_dir(host: &dyn SpokeHost) -> Option<PathBuf> {
    host.profile_dir()
        .map(Path::to_path_buf)
        .or_else(|| resolve_ai_dir(host))
}

fn trim_js_ws(val: &str) -> &str {
    val.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn non_empty(val: Option<&str>) -> Option<String> {
    val.map(trim_js_ws)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn read_api_key_secret(host: &dyn SpokeHost) -> Option<String> {
    let raw = host.read_secret("ai:api_key").ok().flatten()?;
    let trimmed = trim_js_ws(&raw);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            return non_empty(parsed["apiKey"].as_str());
        }
        return None;
    }
    Some(trimmed.to_owned())
}

pub fn load_ai_config(host: &dyn SpokeHost, ai_dir: &Path) -> AiConfig {
    let env_url = env::var("MORROW_AI_BASE_URL").ok();
    let env_model = env::var("MORROW_AI_MODEL").ok();
    let env_api_key = env::var("MORROW_AI_API_KEY").ok();
    let env_xai_key = env::var("XAI_API_KEY").ok();
    load_ai_config_with_env(
        host,
        ai_dir,
        env_url.as_deref(),
        env_model.as_deref(),
        env_api_key.as_deref(),
        env_xai_key.as_deref(),
    )
}

pub fn load_ai_config_with_env(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    env_url: Option<&str>,
    env_model: Option<&str>,
    env_api_key: Option<&str>,
    env_xai_key: Option<&str>,
) -> AiConfig {
    let secret_api_key = read_api_key_secret(host);
    let secret_cfg: Value = host
        .read_secret("ai-config")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    let file_cfg = read_json_or(&ai_dir.join("ai.json"), json!({})).unwrap_or_else(|_| json!({}));

    let raw_auth_mode = non_empty(file_cfg["authMode"].as_str())
        .or_else(|| non_empty(secret_cfg["authMode"].as_str()));
    let auth_mode = if raw_auth_mode.as_deref() == Some("chatgpt") {
        "chatgpt".to_owned()
    } else {
        "api_key".to_owned()
    };

    AiConfig {
        base_url: non_empty(file_cfg["baseUrl"].as_str())
            .or_else(|| non_empty(secret_cfg["baseUrl"].as_str()))
            .or_else(|| non_empty(env_url))
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned()),
        model: non_empty(file_cfg["model"].as_str())
            .or_else(|| non_empty(secret_cfg["model"].as_str()))
            .or_else(|| non_empty(env_model))
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned()),
        api_key: secret_api_key
            .or_else(|| non_empty(file_cfg["apiKey"].as_str()))
            .or_else(|| non_empty(secret_cfg["apiKey"].as_str()))
            .or_else(|| non_empty(env_api_key))
            .or_else(|| non_empty(env_xai_key))
            .unwrap_or_default(),
        auth_mode,
        chatgpt_model: non_empty(file_cfg["chatgptModel"].as_str())
            .or_else(|| non_empty(secret_cfg["chatgptModel"].as_str()))
            .unwrap_or_default(),
        #[cfg(test)]
        chatgpt_endpoint: non_empty(file_cfg["chatgptEndpoint"].as_str())
            .or_else(|| non_empty(secret_cfg["chatgptEndpoint"].as_str()))
            .unwrap_or_default(),
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// FIPS 180-4 SHA-256 hex digest with zero external crate dependencies.
pub fn sha256_hex(data: &[u8]) -> String {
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
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let (chunks, _) = padded.as_chunks::<64>();
    for chunk in chunks {
        let mut w = [0u32; 64];
        let (words, _) = chunk.as_chunks::<4>();
        for (i, bytes) in words.iter().enumerate() {
            w[i] = u32::from_be_bytes(*bytes);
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
        let next = [a, b, c, d, e, f, g, hh];
        for (slot, delta) in h.iter_mut().zip(next.iter()) {
            *slot = slot.wrapping_add(*delta);
        }
    }
    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

fn consent_fingerprint(
    version_tag: Value,
    cfg: &AiConfig,
    destination: &str,
    registration: &Value,
) -> String {
    let key = if cfg.auth_mode == "chatgpt" {
        ""
    } else {
        cfg.api_key.as_str()
    };
    let payload = json!([
        version_tag,
        cfg.auth_mode,
        destination,
        cfg.active_model(),
        registration,
        key
    ]);
    sha256_hex(payload.to_string().as_bytes())
}

fn is_chatgpt_token_expired(expires_at: Option<&Value>) -> bool {
    let Some(val) = expires_at else {
        return false;
    };
    if val.is_null() {
        return false;
    }
    let cur_ms = now_ms() as f64;
    if let Some(n) = val.as_f64() {
        if !n.is_finite() || n <= 0.0 {
            return true;
        }
        let expires_ms = if n < 10_000_000_000.0 { n * 1000.0 } else { n };
        return expires_ms <= cur_ms;
    }
    if let Some(s) = val.as_str().map(str::trim) {
        if s.is_empty() {
            return false;
        }
        let normalized;
        let candidate = if let Some(prefix) = s.strip_suffix("+00:00") {
            normalized = format!("{prefix}Z");
            normalized.as_str()
        } else {
            s
        };
        return match parse_iso_opt(Some(candidate)) {
            Some(ms) => (ms as f64) <= cur_ms,
            None => true,
        };
    }
    true
}

fn active_chatgpt_registration(host: &dyn SpokeHost) -> Result<(String, Value), String> {
    let raw = host
        .read_secret("ai:chatgpt_credentials")
        .map_err(|_| "Connect ChatGPT in Settings -> AI.".to_owned())?
        .ok_or_else(|| "Connect ChatGPT in Settings -> AI.".to_owned())?;
    let creds: Value =
        serde_json::from_str(&raw).map_err(|_| "Connect ChatGPT in Settings -> AI.".to_owned())?;
    if creds.get("version").and_then(Value::as_u64) != Some(1) {
        return Err("Connect ChatGPT in Settings -> AI.".into());
    }
    let active_id = creds["activeId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Connect ChatGPT in Settings -> AI.".to_owned())?;
    let regs = creds["registrations"]
        .as_array()
        .ok_or_else(|| "Connect ChatGPT in Settings -> AI.".to_owned())?;
    let reg = regs
        .iter()
        .find(|entry| entry["id"].as_str().map(str::trim) == Some(active_id))
        .ok_or_else(|| "Connect ChatGPT in Settings -> AI.".to_owned())?;
    let has_required_scopes = reg["scopes"].as_array().is_some_and(|scopes| {
        scopes.iter().any(|s| s.as_str() == Some("resource.invoke"))
            && scopes
                .iter()
                .any(|s| s.as_str() == Some("chatgpt.tokens.use.direct"))
    });
    let has_token = reg["accessToken"]
        .as_str()
        .is_some_and(|t| !t.trim().is_empty());
    if reg["connected"].as_bool() != Some(true) || !has_required_scopes || !has_token {
        return Err("Connect ChatGPT in Settings -> AI.".into());
    }
    if is_chatgpt_token_expired(reg.get("expiresAt")) {
        return Err("Your ChatGPT session expired. Reconnect ChatGPT in Settings -> AI.".into());
    }
    Ok((active_id.to_owned(), reg.clone()))
}

pub fn chatgpt_access_token(host: &dyn SpokeHost) -> Result<String, String> {
    let (_, reg) = active_chatgpt_registration(host)?;
    Ok(reg["accessToken"].as_str().unwrap_or("").trim().to_owned())
}

fn verify_chatgpt_credentials(host: &dyn SpokeHost) -> Result<Value, String> {
    let (active_id, reg) =
        active_chatgpt_registration(host).map_err(|_| AUTO_BLOCKED_MSG.to_owned())?;
    if reg["backgroundConsent"].as_bool() != Some(true) {
        return Err(AUTO_BLOCKED_MSG.into());
    }
    Ok(Value::String(active_id))
}

/// Strict automatic/background AI consent gate matching `host/ai-consent.js`.
/// Refuses when background grant is absent, revoked, missing scopes, missing/invalid fingerprint,
/// unready ChatGPT session, or bound to a different endpoint/model/key/account.
pub fn verify_automatic_consent(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    cfg: &AiConfig,
) -> Result<(), String> {
    if !cfg.has_key() {
        return Err(AUTO_BLOCKED_MSG.into());
    }
    let destination = cfg.completions_url()?;
    if cfg.active_model().is_empty() {
        return Err(AUTO_BLOCKED_MSG.into());
    }
    let registration = if cfg.auth_mode == "chatgpt" {
        verify_chatgpt_credentials(host)?
    } else {
        Value::String(String::new())
    };
    let consent = read_json_or(&ai_dir.join("ai-consent.json"), json!({}))
        .map_err(|_| AUTO_BLOCKED_MSG.to_owned())?;
    if consent["background"].as_bool() != Some(true) {
        return Err(AUTO_BLOCKED_MSG.into());
    }
    let core_scope = consent["scopes"]["core"].as_u64();
    let bg_scope = consent["scopes"]["background"].as_u64();
    if core_scope != Some(1) || bg_scope != Some(1) {
        return Err(AUTO_BLOCKED_MSG.into());
    }

    let format = consent["format"].as_str().unwrap_or("");
    let manual = consent["manual"].as_bool().unwrap_or(false);
    let legacy_version = consent["version"].as_u64();
    let valid_grant_format = format == "ai-background-v1"
        || (format == "scoped-ai-use-v1" && manual)
        || (format.is_empty() && manual && matches!(legacy_version, Some(1..=4)));
    if !valid_grant_format {
        return Err(AUTO_BLOCKED_MSG.into());
    }

    let Some(fp) = consent["fingerprint"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    else {
        return Err(AUTO_BLOCKED_MSG.into());
    };
    let tag = if format.is_empty() {
        json!(legacy_version.unwrap_or(1))
    } else {
        json!("scoped-ai-use-v1")
    };
    let expected = consent_fingerprint(tag, cfg, &destination, &registration);
    if !ct_eq(fp.as_bytes(), expected.as_bytes()) {
        return Err(AUTO_BLOCKED_MSG.into());
    }

    Ok(())
}

/// Manual AI consent verification for interactive skill dry-runs.
/// Uses bounded `O_NOFOLLOW` + `nlink == 1` reading of `<ai_dir>/ai-consent.json`,
/// allows absent consent or non-revoked `ai-background-v1` (even when `background: false`),
/// verifies `scopes.core == 1` + constant-time fingerprint for `scoped-ai-use-v1`/legacy records,
/// and fails closed on revoked/disabled/corrupt/symlinked/hardlinked consent files.
pub fn verify_manual_skill_consent(
    host: &dyn SpokeHost,
    ai_dir: &Path,
    cfg: &AiConfig,
) -> Result<(), String> {
    if !cfg.has_key() {
        return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
    }
    let destination = cfg
        .completions_url()
        .map_err(|_| MANUAL_CONSENT_BLOCKED_MSG.to_owned())?;
    if cfg.active_model().is_empty() {
        return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
    }
    let registration = if cfg.auth_mode == "chatgpt" {
        let (active_id, _) =
            active_chatgpt_registration(host).map_err(|_| MANUAL_CONSENT_BLOCKED_MSG.to_owned())?;
        Value::String(active_id)
    } else {
        Value::String(String::new())
    };
    let raw = read_regular_text_bounded(&ai_dir.join("ai-consent.json"), MAX_STORE_BYTES)
        .map_err(|_| MANUAL_CONSENT_BLOCKED_MSG.to_owned())?;
    let Some(raw) = raw else {
        return Ok(());
    };
    let consent: Value =
        serde_json::from_str(&raw).map_err(|_| MANUAL_CONSENT_BLOCKED_MSG.to_owned())?;
    if !consent.is_object() {
        return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
    }
    if consent["revoked"].as_bool() == Some(true) || consent["manual"].as_bool() == Some(false) {
        return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
    }
    let format = consent["format"].as_str().unwrap_or("");
    if format == "ai-background-v1" {
        if let Some(core_val) = consent.pointer("/scopes/core") {
            if core_val.as_u64() != Some(1) {
                return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
            }
        }
        return Ok(());
    }
    let legacy_version = consent["version"].as_u64();
    let requires_scoped_check = format == "scoped-ai-use-v1"
        || (format.is_empty() && matches!(legacy_version, Some(1..=4)));
    if !requires_scoped_check {
        return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
    }
    if consent["manual"].as_bool() != Some(true) || consent["scopes"]["core"].as_u64() != Some(1) {
        return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
    }
    let Some(fp) = consent["fingerprint"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    else {
        return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
    };
    let tag = if format.is_empty() {
        json!(legacy_version.unwrap_or(1))
    } else {
        json!("scoped-ai-use-v1")
    };
    let expected = consent_fingerprint(tag, cfg, &destination, &registration);
    if !ct_eq(fp.as_bytes(), expected.as_bytes()) {
        return Err(MANUAL_CONSENT_BLOCKED_MSG.into());
    }
    Ok(())
}

fn extract_responses_output_text(resp: &Value, secret: &str) -> Result<String, String> {
    if let Some(items) = resp.get("output").and_then(Value::as_array) {
        for item in items {
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some("refusal") {
                        let msg = part
                            .get("refusal")
                            .or_else(|| part.get("text"))
                            .and_then(Value::as_str);
                        return Err(sanitize_chatgpt_error_message(
                            "ChatGPT declined the request.",
                            msg,
                            secret,
                        ));
                    }
                }
            }
        }
    }
    if let Some(text) = resp.get("output_text").and_then(Value::as_str) {
        if !text.is_empty() {
            return Ok(text.to_owned());
        }
    }
    let mut out = String::new();
    if let Some(items) = resp.get("output").and_then(Value::as_array) {
        for item in items {
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for part in parts {
                    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(kind, "output_text" | "text" | "") {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        }
                    }
                }
            } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
        }
    }
    Ok(out)
}

pub(crate) fn parse_chatgpt_responses_body(raw: &str) -> Result<String, String> {
    parse_chatgpt_responses_body_with_secret(raw, "")
}

pub(crate) fn parse_chatgpt_responses_body_with_secret(
    raw: &str,
    secret: &str,
) -> Result<String, String> {
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') {
        let parsed: Value = serde_json::from_str(trimmed)
            .map_err(|_| "The AI endpoint returned invalid JSON.".to_owned())?;
        if let Some(err_msg) = parsed["error"]["message"].as_str() {
            return Err(sanitize_chatgpt_error_message(
                "ChatGPT request failed.",
                Some(err_msg),
                secret,
            ));
        }
        if parsed.get("error").is_some_and(|v| !v.is_null()) {
            return Err("ChatGPT request failed.".into());
        }
        if let Some(status) = parsed.get("status").and_then(Value::as_str) {
            if status != "completed" {
                return Err(sanitize_chatgpt_error_message(
                    "ChatGPT response did not complete.",
                    Some(status),
                    secret,
                ));
            }
        }
        let text = extract_responses_output_text(&parsed, secret)?;
        if text.is_empty() {
            return Err("The model returned no text content.".into());
        }
        return Ok(text);
    }

    let mut delta_text = String::new();
    let mut completed_text = String::new();
    let mut seen_completed = false;

    for raw_line in raw.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let data = rest.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(d) = ev.get("delta").and_then(Value::as_str) {
                    delta_text.push_str(d);
                }
            }
            "response.completed" => {
                let resp_obj = &ev["response"];
                if let Some(err_msg) = resp_obj["error"]["message"].as_str() {
                    return Err(sanitize_chatgpt_error_message(
                        "ChatGPT request failed.",
                        Some(err_msg),
                        secret,
                    ));
                }
                if resp_obj.get("error").is_some_and(|v| !v.is_null()) {
                    return Err("ChatGPT request failed.".into());
                }
                let status = resp_obj.get("status").and_then(Value::as_str).unwrap_or("");
                if status != "completed" {
                    return Err(sanitize_chatgpt_error_message(
                        "ChatGPT response did not complete.",
                        Some(if status.is_empty() {
                            "incomplete"
                        } else {
                            status
                        }),
                        secret,
                    ));
                }
                seen_completed = true;
                completed_text = extract_responses_output_text(resp_obj, secret)?;
            }
            "response.incomplete" | "response.failed" => {
                let msg = ev["response"]["error"]["message"]
                    .as_str()
                    .or_else(|| ev["error"]["message"].as_str());
                return Err(sanitize_chatgpt_error_message(
                    "ChatGPT response ended early.",
                    msg,
                    secret,
                ));
            }
            "response.refusal.delta" | "response.refusal.done" => {
                let msg = ev["delta"].as_str().or_else(|| ev["refusal"].as_str());
                return Err(sanitize_chatgpt_error_message(
                    "ChatGPT declined the request.",
                    msg,
                    secret,
                ));
            }
            "error" => {
                let msg = ev["error"]["message"]
                    .as_str()
                    .or_else(|| ev["message"].as_str());
                return Err(sanitize_chatgpt_error_message(
                    "ChatGPT stream error.",
                    msg,
                    secret,
                ));
            }
            _ => {}
        }
    }

    if !seen_completed {
        return Err("ChatGPT response stream ended before completion.".into());
    }
    let text = if !delta_text.is_empty() {
        delta_text
    } else {
        completed_text
    };
    if text.is_empty() {
        return Err("The model returned no text content.".into());
    }
    Ok(text)
}

pub fn chat_completions(
    host: &dyn SpokeHost,
    cfg: &AiConfig,
    messages: Vec<Value>,
    temperature: f32,
) -> Result<String, String> {
    chat_completions_with_cancel(host, cfg, messages, temperature, None)
}

pub fn chat_completions_with_cancel(
    host: &dyn SpokeHost,
    cfg: &AiConfig,
    messages: Vec<Value>,
    temperature: f32,
    extra_cancel: Option<Arc<AtomicBool>>,
) -> Result<String, String> {
    let url = cfg.completions_url()?;
    let is_chatgpt = cfg.auth_mode == "chatgpt";
    let bearer_token = if is_chatgpt {
        chatgpt_access_token(host)?
    } else {
        if cfg.api_key.is_empty() {
            return Err("Choose ChatGPT or add an API key in Settings -> AI.".into());
        }
        cfg.api_key.clone()
    };
    let model = cfg.active_model().to_owned();
    if model.is_empty() {
        return Err("Model id is required.".into());
    }
    let cancel = host.active_request_cancellation();
    if is_cancelled(cancel.as_ref(), extra_cancel.as_ref()) {
        return Err(CANCELLED_ERR.to_owned());
    }

    let client = resolve_ai_http_client(Some(host), &url)?;

    run_ai_future_on_host(Some(host), async move {
        let payload = if is_chatgpt {
            let input: Vec<Value> = messages
                .into_iter()
                .map(|m| {
                    let role = match m.get("role").and_then(Value::as_str).unwrap_or("user") {
                        "system" => "developer",
                        other => other,
                    };
                    json!({
                        "role": role,
                        "content": m.get("content").cloned().unwrap_or_else(|| json!("")),
                    })
                })
                .collect();
            serde_json::to_string(&json!({
                "model": model,
                "store": false,
                "stream": true,
                "input": input,
            }))
            .map_err(|e| e.to_string())?
        } else {
            serde_json::to_string(&json!({
                "model": model,
                "temperature": temperature,
                "messages": messages,
            }))
            .map_err(|e| e.to_string())?
        };
        let mut req = client
            .post(&url)
            .timeout(AI_REQUEST_TIMEOUT)
            .bearer_auth(&bearer_token)
            .header("content-type", "application/json")
            .body(payload);
        if is_chatgpt {
            req = req.header("accept", "text/event-stream, application/json");
        }
        let resp = await_or_cancel(req.send(), cancel.as_ref(), extra_cancel.as_ref())
            .await?
            .map_err(|e| classify_reqwest_error(&e))?;
        let status = resp.status();
        let bytes =
            await_or_cancel(read_bounded_bytes(resp), cancel.as_ref(), extra_cancel.as_ref())
                .await??;
        if !status.is_success() {
            return Err(sanitize_ai_http_error(status.as_u16(), &bytes, &bearer_token));
        }
        let body = String::from_utf8(bytes)
            .map_err(|_| "AI response contained invalid UTF-8.".to_owned())?;
        if is_chatgpt {
            return parse_chatgpt_responses_body_with_secret(&body, &bearer_token);
        }
        let parsed: Value = serde_json::from_str(&body)
            .map_err(|_| "The AI endpoint returned invalid JSON.".to_owned())?;
        if let Some(content) = parsed["choices"][0]["message"]["content"].as_str() {
            return Ok(content.to_owned());
        }
        if let Some(content) = parsed["output_text"].as_str() {
            return Ok(content.to_owned());
        }
        Err("The model returned no text content.".into())
    })?
}

pub fn extract_json(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Ok(val);
    }
    if let Some(stripped) = trimmed
        .strip_prefix("```json")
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
    Err("The model did not return valid JSON.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::Window;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    struct StubHost;
    impl SpokeHost for StubHost {
        fn profile_dir(&self) -> Option<&Path> {
            None
        }
        fn window(&self) -> Window {
            Window::Main
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, _channel: &str, _payload: Value) {}
        fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
    }

    #[test]
    fn chat_completions_rejects_oversized_streaming_response_before_full_buffer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sent_bytes = Arc::new(AtomicUsize::new(0));
        let sent_ref = Arc::clone(&sent_bytes);

        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 4096];
                let _ = stream.read(&mut req_buf);
                let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                if stream.write_all(header.as_bytes()).is_err() {
                    return;
                }
                let chunk_payload = vec![b'a'; 64 * 1024];
                let chunk_frame = format!("{:x}\r\n", chunk_payload.len());
                // Attempt to stream 16 MiB (well over 4 MiB cap) and stop once client closes socket.
                for _ in 0..256 {
                    if stream.write_all(chunk_frame.as_bytes()).is_err()
                        || stream.write_all(&chunk_payload).is_err()
                        || stream.write_all(b"\r\n").is_err()
                    {
                        break;
                    }
                    sent_ref.fetch_add(chunk_payload.len(), Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(2));
                }
                let _ = stream.write_all(b"0\r\n\r\n");
            }
        });

        let cfg = AiConfig {
            base_url: format!("http://{addr}/v1"),
            model: "synthetic-model".to_owned(),
            api_key: "sk-test-1234".to_owned(),
            auth_mode: "api_key".to_owned(),
            chatgpt_model: String::new(),
            chatgpt_endpoint: String::new(),
        };
        let err = chat_completions(
            &StubHost,
            &cfg,
            vec![json!({ "role": "user", "content": "hi" })],
            0.0,
        )
        .unwrap_err();
        let _ = server.join();
        assert!(
            err.contains("output limit") || err.contains("too large"),
            "expected explicit size-limit error, got: {err}"
        );
        // Must abort early rather than buffering all 8 MiB.
        assert!(
            sent_bytes.load(Ordering::SeqCst) < 6 * 1024 * 1024,
            "server streamed too many bytes before client aborted: {}",
            sent_bytes.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn shared_ai_runtime_and_client_reuse_and_run_concurrently_without_blocking() {
        use std::time::Instant;

        let h1 = shared_ai_runtime_handle().expect("shared handle");
        let h2 = shared_ai_runtime_handle().expect("shared handle");
        assert!(std::ptr::eq(h1, h2), "runtime handle must be reused");

        let c1 = shared_ai_http_client().expect("shared client");
        let c2 = shared_ai_http_client().expect("shared client");
        assert!(std::ptr::eq(c1, c2), "HTTP client must be reused");

        // Concurrent calls from two OS threads (mirroring SpokePool's 2 AI workers) must not
        // serialize behind a single current_thread block_on mutex.
        let slow_started = Arc::new(AtomicBool::new(false));
        let slow_started_bg = Arc::clone(&slow_started);
        let slow_thread = std::thread::spawn(move || {
            run_ai_future(async move {
                slow_started_bg.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(300)).await;
                "slow"
            })
            .unwrap()
        });
        while !slow_started.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let fast_start = Instant::now();
        let fast_res = run_ai_future(async { "fast" }).unwrap();
        let fast_elapsed = fast_start.elapsed();
        assert_eq!(fast_res, "fast");
        assert!(
            fast_elapsed < Duration::from_millis(180),
            "fast concurrent future serialized behind slow call: {fast_elapsed:?}"
        );
        assert_eq!(slow_thread.join().unwrap(), "slow");

        // Safe when invoked from inside an existing Tokio runtime context.
        let nested_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let nested_val = nested_rt.block_on(async { run_ai_future(async { 42usize }).unwrap() });
        assert_eq!(nested_val, 42);
    }

    #[test]
    fn resolves_shared_app_runtime_and_http_client_from_spoke_host() {
        use morrow_ipc_dispatcher::runtime_seam::{HttpClientHandle, RuntimeHandle};
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let (handle_tx, handle_rx) = std::sync::mpsc::sync_channel(1);
        let (rt_stop_tx, rt_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let rt_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = handle_tx.send(rt.handle().clone());
            let _ = rt.block_on(rt_stop_rx);
        });
        let host_handle = handle_rx.recv().unwrap();
        let host_client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let http_handle_calls = Arc::new(AtomicUsize::new(0));

        struct RuntimeAwareHost {
            rt_handle: Arc<tokio::runtime::Handle>,
            http_client: Arc<reqwest::Client>,
            http_handle_calls: Arc<AtomicUsize>,
        }
        impl SpokeHost for RuntimeAwareHost {
            fn profile_dir(&self) -> Option<&Path> {
                None
            }
            fn window(&self) -> morrow_ipc_dispatcher::Window {
                morrow_ipc_dispatcher::Window::Main
            }
            fn reader_seed(&self) -> Option<&Value> {
                None
            }
            fn emit_event(&mut self, _channel: &str, _payload: Value) {}
            fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
                Ok(())
            }
            fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
            fn runtime_handle(&self) -> Option<RuntimeHandle> {
                Some(RuntimeHandle::new(Arc::clone(&self.rt_handle)))
            }
            fn http_client_handle(&self, profile: HttpProfile) -> Option<HttpClientHandle> {
                if profile == HttpProfile::StandardNoRedirect {
                    self.http_handle_calls.fetch_add(1, Ordering::SeqCst);
                    return Some(HttpClientHandle::new(profile, Arc::clone(&self.http_client)));
                }
                None
            }
        }

        let host = RuntimeAwareHost {
            rt_handle: Arc::new(host_handle.clone()),
            http_client: Arc::new(host_client),
            http_handle_calls: Arc::clone(&http_handle_calls),
        };
        let resolved_rt = resolve_ai_runtime_handle(Some(&host)).expect("host runtime");
        assert_eq!(resolved_rt.id(), host_handle.id());
        assert!(
            resolve_ai_http_client(Some(&host), "https://api.example.invalid/v1/chat/completions")
                .is_ok()
        );
        assert_eq!(http_handle_calls.load(Ordering::SeqCst), 1);
        assert!(
            resolve_ai_http_client(Some(&host), "HTTPS://api.example.invalid/v1/chat/completions")
                .is_ok()
        );
        assert_eq!(http_handle_calls.load(Ordering::SeqCst), 2);
        assert!(
            resolve_ai_http_client(Some(&host), "http://127.0.0.1:11434/v1/chat/completions")
                .is_ok()
        );
        assert_eq!(
            http_handle_calls.load(Ordering::SeqCst),
            2,
            "http:// target must bypass https_only StandardNoRedirect pool"
        );

        // End-to-end local HTTP completion must succeed even when host StandardNoRedirect has https_only(true).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"choices":[{"message":{"content":"local-ok"}}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        let cfg = AiConfig {
            base_url: format!("http://{addr}/v1"),
            model: "local-ollama".to_owned(),
            api_key: "sk-local".to_owned(),
            auth_mode: "api_key".to_owned(),
            chatgpt_model: String::new(),
            chatgpt_endpoint: String::new(),
        };
        let reply = chat_completions(
            &host,
            &cfg,
            vec![json!({ "role": "user", "content": "ping" })],
            0.0,
        )
        .expect("local http:// AI endpoint must work with https_only host pool");
        let _ = server.join();
        assert_eq!(reply, "local-ok");
        assert_eq!(http_handle_calls.load(Ordering::SeqCst), 2);

        // Fallback when SpokeHost returns None keeps offline tests working.
        let fallback_rt = resolve_ai_runtime_handle(None).expect("fallback runtime");
        assert_eq!(
            fallback_rt.id(),
            shared_ai_runtime_handle().expect("shared").id()
        );
        let _ = rt_stop_tx.send(());
        let _ = rt_thread.join();
    }

    #[test]
    fn parse_chatgpt_responses_body_rejects_json_and_sse_refusal() {
        let json_refusal = r#"{"status":"completed","output":[{"content":[{"type":"refusal","refusal":"policy"},{"type":"output_text","text":"ok"}]}]}"#;
        assert!(parse_chatgpt_responses_body(json_refusal).is_err());

        let sse_refusal = concat!(
            "data: {\"type\":\"response.refusal.done\",\"refusal\":\"declined\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n"
        );
        assert!(parse_chatgpt_responses_body(sse_refusal).is_err());
    }

    #[test]
    fn ai_request_timeout_allows_long_responses_and_http_errors_are_redacted() {
        assert!(
            AI_REQUEST_TIMEOUT >= Duration::from_secs(120),
            "AI_REQUEST_TIMEOUT should allow long model responses (>= 120s)"
        );

        let secret = "sk-live-secret-token-value";
        let html_leak = b"<html><body>Authorization: Bearer sk-live-secret-token-value\r\nSet-Cookie: sid=abc</body></html>";
        let err_html = sanitize_ai_http_error(502, html_leak, secret);
        assert!(err_html.contains("[HTTP 502]"), "got: {err_html}");
        assert!(!err_html.contains(secret), "secret leaked: {err_html}");
        assert!(!err_html.contains("Set-Cookie"), "header leaked: {err_html}");
        assert!(!err_html.contains("<html"), "html leaked: {err_html}");

        let json_leak = json!({
            "error": {
                "message": format!("Invalid key {secret} and token eyJhbGciOiJIUzI1NiJ9.payload.sig")
            }
        })
        .to_string();
        let err_json = sanitize_ai_http_error(401, json_leak.as_bytes(), secret);
        assert!(err_json.contains("[HTTP 401]"), "got: {err_json}");
        assert!(!err_json.contains(secret), "secret leaked: {err_json}");
        assert!(!err_json.contains("eyJhbGciOiJIUzI1NiJ9"), "jwt leaked: {err_json}");
        assert!(err_json.contains("[redacted]"), "expected redaction marker: {err_json}");
    }

    #[test]
    fn redact_error_snippet_strips_controls_and_embedded_query_secrets() {
        let raw = "Upstream\x00\x07\x1b error at https://api.test/v1?api_key=abc123 and https://api.test/v2?foo=1&access_token=tok999 and ?token=xyz";
        let redacted = redact_error_snippet(raw, "");
        assert!(!redacted.chars().any(char::is_control), "control char leaked: {redacted:?}");
        assert!(!redacted.contains("abc123"), "api_key leaked: {redacted}");
        assert!(!redacted.contains("tok999"), "access_token leaked: {redacted}");
        assert!(!redacted.contains("xyz"), "token leaked: {redacted}");
    }

    #[test]
    fn parse_chatgpt_responses_body_redacts_json_and_sse_errors() {
        let bearer = "chatgpt-secret-bearer-token-999";

        let json_err = json!({
            "error": {
                "message": format!("Bad auth {bearer} at https://api.test?api_key=leak123\x07")
            }
        })
        .to_string();
        let err1 = parse_chatgpt_responses_body_with_secret(&json_err, bearer).unwrap_err();
        assert!(!err1.contains(bearer), "bearer leaked: {err1}");
        assert!(!err1.contains("leak123"), "query secret leaked: {err1}");
        assert!(!err1.chars().any(char::is_control), "control char leaked: {err1:?}");

        let sse_failed = format!(
            "data: {}\n\n",
            json!({
                "type": "response.failed",
                "response": {
                    "error": {
                        "message": format!("Authorization: Bearer {bearer}\nSet-Cookie: sid=1")
                    }
                }
            })
        );
        let err2 = parse_chatgpt_responses_body_with_secret(&sse_failed, bearer).unwrap_err();
        assert_eq!(err2, "ChatGPT response ended early.");

        let sse_error = format!(
            "data: {}\n\n",
            json!({
                "type": "error",
                "error": {
                    "message": format!("Stream failed for {bearer} https://x.test?token=tok456")
                }
            })
        );
        let err3 = parse_chatgpt_responses_body_with_secret(&sse_error, bearer).unwrap_err();
        assert!(!err3.contains(bearer), "bearer leaked: {err3}");
        assert!(!err3.contains("tok456"), "token leaked: {err3}");
    }

    #[test]
    fn streaming_reqwest_error_is_classified_without_leaking_url_or_query() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                // Write malformed chunked encoding to force a body-streaming reqwest::Error.
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nZZZ\r\n",
                );
                let _ = stream.flush();
            }
        });
        let secret_query = "super-secret-query-param";
        let cfg = AiConfig {
            base_url: format!("http://{addr}/v1/chat/completions?api_key={secret_query}"),
            model: "synthetic-model".to_owned(),
            api_key: "sk-test-1234".to_owned(),
            auth_mode: "api_key".to_owned(),
            chatgpt_model: String::new(),
            chatgpt_endpoint: String::new(),
        };
        let err = chat_completions(
            &StubHost,
            &cfg,
            vec![json!({ "role": "user", "content": "hi" })],
            0.0,
        )
        .unwrap_err();
        let _ = server.join();
        assert!(!err.contains(secret_query), "query leaked in stream error: {err}");
        assert!(!err.contains(&addr.to_string()), "URL leaked in stream error: {err}");
        assert_eq!(err, "AI request failed. Check your connection and try again.");
    }
}
