use crate::store::read_json_or;
use morrow_ipc_dispatcher::spoke::SpokeHost;
use serde_json::{json, Value};
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

pub const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
pub const DEFAULT_MODEL: &str = "grok-4.7";
pub const CONSENT_REQUIRED_CODE: &str = "ai-consent-required";
pub const AUTO_BLOCKED_MSG: &str =
    "Automatic processing is off. Check Automatic processing in Settings -> AI.";

#[derive(Clone, Debug)]
pub struct AiConfig {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub auth_mode: String,
    pub chatgpt_model: String,
}

impl AiConfig {
    pub fn has_key(&self) -> bool {
        self.auth_mode == "chatgpt" || !self.api_key.is_empty()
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
            "https://api.openai.com/v1/responses".to_owned()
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

fn non_empty(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn read_api_key_secret(host: &dyn SpokeHost) -> Option<String> {
    let raw = host.read_secret("ai:api_key").ok().flatten()?;
    let trimmed = raw.trim();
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
    let secret_api_key = read_api_key_secret(host);
    let secret_cfg: Value = host
        .read_secret("ai-config")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    let file_cfg = read_json_or(&ai_dir.join("ai.json"), json!({})).unwrap_or_else(|_| json!({}));

    let env_url = env::var("MORROW_AI_BASE_URL").ok();
    let env_model = env::var("MORROW_AI_MODEL").ok();
    let env_key = env::var("MORROW_AI_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("XAI_API_KEY").ok());

    let auth_mode = if file_cfg["authMode"].as_str() == Some("chatgpt")
        || secret_cfg["authMode"].as_str() == Some("chatgpt")
    {
        "chatgpt".to_owned()
    } else {
        "api_key".to_owned()
    };

    AiConfig {
        base_url: non_empty(env_url.as_deref())
            .or_else(|| non_empty(file_cfg["baseUrl"].as_str()))
            .or_else(|| non_empty(secret_cfg["baseUrl"].as_str()))
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned()),
        model: non_empty(env_model.as_deref())
            .or_else(|| non_empty(file_cfg["model"].as_str()))
            .or_else(|| non_empty(secret_cfg["model"].as_str()))
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned()),
        api_key: non_empty(env_key.as_deref())
            .or(secret_api_key)
            .or_else(|| non_empty(file_cfg["apiKey"].as_str()))
            .or_else(|| non_empty(secret_cfg["apiKey"].as_str()))
            .unwrap_or_default(),
        auth_mode,
        chatgpt_model: non_empty(file_cfg["chatgptModel"].as_str())
            .or_else(|| non_empty(secret_cfg["chatgptModel"].as_str()))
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

fn verify_chatgpt_credentials(host: &dyn SpokeHost) -> Result<Value, String> {
    let raw = host
        .read_secret("ai:chatgpt_credentials")
        .map_err(|_| AUTO_BLOCKED_MSG.to_owned())?
        .ok_or_else(|| AUTO_BLOCKED_MSG.to_owned())?;
    let creds: Value = serde_json::from_str(&raw).map_err(|_| AUTO_BLOCKED_MSG.to_owned())?;
    if creds.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(AUTO_BLOCKED_MSG.into());
    }
    let active_id = creds["activeId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AUTO_BLOCKED_MSG.to_owned())?;
    let regs = creds["registrations"]
        .as_array()
        .ok_or_else(|| AUTO_BLOCKED_MSG.to_owned())?;
    let reg = regs
        .iter()
        .find(|entry| entry["id"].as_str().map(str::trim) == Some(active_id))
        .ok_or_else(|| AUTO_BLOCKED_MSG.to_owned())?;
    let has_required_scopes = reg["scopes"].as_array().is_some_and(|scopes| {
        scopes.iter().any(|s| s.as_str() == Some("resource.invoke"))
            && scopes
                .iter()
                .any(|s| s.as_str() == Some("chatgpt.tokens.use.direct"))
    });
    let has_token = reg["accessToken"]
        .as_str()
        .is_some_and(|t| !t.trim().is_empty());
    if reg["connected"].as_bool() != Some(true)
        || reg["backgroundConsent"].as_bool() != Some(true)
        || !has_required_scopes
        || !has_token
    {
        return Err(AUTO_BLOCKED_MSG.into());
    }
    Ok(Value::String(active_id.to_owned()))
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

pub fn chat_completions(
    cfg: &AiConfig,
    messages: Vec<Value>,
    temperature: f32,
) -> Result<String, String> {
    let url = cfg.completions_url()?;
    if !cfg.has_key() {
        return Err("Choose ChatGPT or add an API key in Morrow Mail -> AI Setup.".into());
    }
    let model = cfg.active_model().to_owned();
    if model.is_empty() {
        return Err("Model id is required.".into());
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    rt.block_on(async move {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string())?;
        let payload = serde_json::to_string(&json!({
            "model": model,
            "temperature": temperature,
            "messages": messages,
        }))
        .map_err(|e| e.to_string())?;
        let mut req = client
            .post(&url)
            .header("content-type", "application/json")
            .body(payload);
        if !cfg.api_key.is_empty() {
            req = req.bearer_auth(&cfg.api_key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("AI request failed: {e}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("Failed reading AI response: {e}"))?;
        if !status.is_success() {
            let preview: String = body.chars().take(240).collect();
            return Err(format!(
                "AI endpoint returned HTTP {}: {preview}",
                status.as_u16()
            ));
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
    })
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
