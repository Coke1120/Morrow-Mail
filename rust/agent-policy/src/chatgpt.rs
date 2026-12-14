use crate::{consent, provider, runtime, Error};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use ring::signature::{
    RsaPublicKeyComponents, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED,
    RSA_PKCS1_2048_8192_SHA256, RSA_PSS_2048_8192_SHA256,
};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};
use url::Url;

pub(crate) const ISSUER: &str = "https://auth.openai.com";
pub(crate) const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub(crate) const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub(crate) const RESOURCE: &str = "https://api.openai.com/v1";
pub(crate) const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

const TERMINAL_REFRESH_CODES: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

const MAX_CONTROL_HTTP_BYTES: usize = 1024 * 1024;
const MAX_SSE_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_SSE_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const MAX_JWT_LEN: usize = 64 * 1024;
const JWKS_TTL_MS: i64 = 5 * 60 * 1000;
const MODEL_CACHE_TTL_MS: i64 = 5 * 60 * 1000;
const CLOCK_TOLERANCE_MS: i64 = 5_000;
const REFRESH_WINDOW_MS: i64 = 30_000;

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_SSE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const HTTP_SSE_CHUNK_TIMEOUT: Duration = Duration::from_secs(60);

const MSG_UNREACHABLE: &str = "ChatGPT could not be reached. Check your connection and retry.";
const MSG_ABORTED: &str = "ChatGPT request cancelled because the connection or AI mode changed.";
const MSG_BAD_TOKEN: &str =
    "ChatGPT token identity, signature, audience, expiry or nonce could not be verified. Start a new sign-in.";

pub(crate) fn zeroize_string(s: &mut String) {
    let mut bytes = std::mem::take(s).into_bytes();
    bytes.fill(0);
    std::hint::black_box(bytes.as_slice());
}

#[derive(Clone, Default)]
pub(crate) struct SecretString(String);

impl SecretString {
    pub(crate) fn new(s: String) -> Self {
        Self(s)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Endpoints {
    pub issuer: String,
    pub authorize_url: String,
    pub token_url: String,
    pub resource: String,
    pub api_base: String,
}

impl Endpoints {
    pub(crate) fn production() -> Self {
        Self {
            issuer: ISSUER.to_owned(),
            authorize_url: AUTHORIZE_URL.to_owned(),
            token_url: TOKEN_URL.to_owned(),
            resource: RESOURCE.to_owned(),
            api_base: RESOURCE.to_owned(),
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct TestEndpoints {
    pub issuer: String,
    pub authorize_url: String,
    pub token_url: String,
    pub resource: String,
    pub api_base: String,
}

#[cfg(test)]
impl From<TestEndpoints> for Endpoints {
    fn from(ep: TestEndpoints) -> Self {
        Self {
            issuer: ep.issuer,
            authorize_url: ep.authorize_url,
            token_url: ep.token_url,
            resource: ep.resource,
            api_base: ep.api_base,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OidcDiscovery {
    pub jwks_uri: String,
    pub revocation_endpoint: String,
}

#[derive(Clone, Debug)]
pub(crate) enum JwkKeyMaterial {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    EcP256 { uncompressed: [u8; 65] },
}

#[derive(Clone, Debug)]
pub(crate) struct JwkEntry {
    pub kid: Option<String>,
    pub alg: Option<String>,
    pub use_: Option<String>,
    pub key_ops: Option<Vec<String>>,
    pub material: JwkKeyMaterial,
}

#[derive(Clone, Debug)]
pub(crate) struct JwksCache {
    pub keys: Vec<JwkEntry>,
    pub fetched_at_ms: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct ModelChoice {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub(crate) struct CachedModels {
    pub fetched_at_ms: i64,
    pub choices: Vec<ModelChoice>,
}

#[derive(Clone, Debug)]
pub(crate) struct VerifiedLogin {
    pub client_id: String,
    pub subject: String,
    pub issuer: String,
    pub email: String,
    pub access_token: SecretString,
    pub refresh_token: SecretString,
    pub id_token: SecretString,
    pub scopes: Vec<String>,
    pub expires_at: i64,
    pub earliest_refresh_at: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct StagedLogin {
    pub login: VerifiedLogin,
    pub selected_account_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum RefreshOutcome {
    Ok(VerifiedLogin),
    Terminal(String),
    Transient(String),
}

pub(crate) struct RefreshInflight {
    state: Mutex<(bool, Option<RefreshOutcome>)>,
    cv: Condvar,
}

impl RefreshInflight {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, None)),
            cv: Condvar::new(),
        }
    }

    fn finish(&self, outcome: RefreshOutcome) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = (true, Some(outcome));
        }
        self.cv.notify_all();
    }

    pub(crate) fn wait(&self) -> Option<RefreshOutcome> {
        let Ok(mut guard) = self.state.lock() else {
            return None;
        };
        while !guard.0 {
            guard = match self.cv.wait(guard) {
                Ok(g) => g,
                Err(_) => return None,
            };
        }
        guard.1.clone()
    }
}

#[derive(Debug)]
pub(crate) enum TokenExchangeError {
    Provider(Box<provider::ProviderError>),
    Message(String),
}

impl TokenExchangeError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Provider(err) => &err.message,
            Self::Message(msg) => msg,
        }
    }

    pub(crate) fn code(&self) -> Option<&str> {
        match self {
            Self::Provider(err) => Some(err.code.as_str()),
            Self::Message(_) => None,
        }
    }
}

pub(crate) struct Lease {
    pub reg_id: String,
    pub access_token: SecretString,
    pub epoch: u64,
    pub generation: u64,
}

impl Lease {
    pub(crate) fn check(&self, profile_dir: &Path) -> Result<(), String> {
        let still_valid = runtime::with_runtime(profile_dir, |rt| {
            rt.request_epoch == self.epoch
                && rt.version_of(&self.reg_id) == self.generation
                && !rt.ended.contains(&self.reg_id)
                && !rt.signing_out.contains(&self.reg_id)
        })?;
        if !still_valid {
            return Err(MSG_ABORTED.to_owned());
        }
        Ok(())
    }
}

pub(crate) fn resolve_network_endpoints(profile_dir: &Path) -> Result<Option<Endpoints>, String> {
    #[cfg(not(test))]
    {
        let _ = profile_dir;
        Ok(Some(Endpoints::production()))
    }
    #[cfg(test)]
    {
        runtime::with_runtime(profile_dir, |rt| rt.test_endpoints.clone().map(Into::into))
    }
}

pub(crate) fn authorize_endpoints(profile_dir: &Path) -> Result<Endpoints, String> {
    #[cfg(not(test))]
    {
        let _ = profile_dir;
        Ok(Endpoints::production())
    }
    #[cfg(test)]
    {
        runtime::with_runtime(profile_dir, |rt| {
            rt.test_endpoints
                .clone()
                .map_or_else(Endpoints::production, Into::into)
        })
    }
}

fn build_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .map_err(|_| MSG_UNREACHABLE.to_owned())
}

fn run_async<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(fut)
}

async fn read_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
    chunk_timeout: Duration,
    limit_msg: &str,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let next = tokio::time::timeout(chunk_timeout, resp.chunk())
            .await
            .map_err(|_| MSG_UNREACHABLE.to_owned())?
            .map_err(|_| MSG_UNREACHABLE.to_owned())?;
        let Some(chunk) = next else {
            break;
        };
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(limit_msg.to_owned());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn header_str(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn validate_trusted_issuer_url(raw: &str, issuer_url: &Url) -> Result<String, String> {
    let parsed = Url::parse(raw)
        .map_err(|_| "ChatGPT identity discovery did not match the supported issuer and endpoints.".to_owned())?;
    #[cfg(not(test))]
    if parsed.scheme() != "https" {
        return Err(
            "ChatGPT identity discovery did not match the supported issuer and endpoints."
                .to_owned(),
        );
    }
    if parsed.origin() != issuer_url.origin()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "ChatGPT identity discovery did not match the supported issuer and endpoints."
                .to_owned(),
        );
    }
    Ok(parsed.into())
}

pub(crate) fn ensure_discovery(
    profile_dir: &Path,
    endpoints: &Endpoints,
) -> Result<OidcDiscovery, String> {
    if let Some(cached) = runtime::with_runtime(profile_dir, |rt| rt.discovery.clone())? {
        return Ok(cached);
    }
    let issuer_url = Url::parse(&endpoints.issuer).map_err(|e| e.to_string())?;
    let discovery_url = format!("{}/.well-known/openid-configuration", endpoints.issuer.trim_end_matches('/'));
    let body = run_async(async {
        let client = build_client(HTTP_CONTROL_TIMEOUT)?;
        let resp = client
            .get(&discovery_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| MSG_UNREACHABLE.to_owned())?;
        if !resp.status().is_success() {
            return Err("ChatGPT identity discovery is unavailable. Retry later.".to_owned());
        }
        read_bounded(
            resp,
            MAX_CONTROL_HTTP_BYTES,
            HTTP_CONTROL_TIMEOUT,
            "ChatGPT identity discovery is unavailable. Retry later.",
        )
        .await
    })?;
    let data: Value = serde_json::from_slice(&body)
        .map_err(|_| "ChatGPT identity discovery is unavailable. Retry later.".to_owned())?;
    let mismatch =
        || "ChatGPT identity discovery did not match the supported issuer and endpoints.".to_owned();
    if data["issuer"].as_str() != Some(endpoints.issuer.as_str())
        || data["authorization_endpoint"].as_str() != Some(endpoints.authorize_url.as_str())
        || data["token_endpoint"].as_str() != Some(endpoints.token_url.as_str())
    {
        return Err(mismatch());
    }
    let jwks_raw = data["jwks_uri"].as_str().ok_or_else(mismatch)?;
    let rev_raw = data["revocation_endpoint"].as_str().ok_or_else(mismatch)?;
    let discovery = OidcDiscovery {
        jwks_uri: validate_trusted_issuer_url(jwks_raw, &issuer_url)?,
        revocation_endpoint: validate_trusted_issuer_url(rev_raw, &issuer_url)?,
    };
    runtime::with_runtime(profile_dir, |rt| {
        rt.discovery = Some(discovery.clone());
    })?;
    Ok(discovery)
}

pub(crate) fn ensure_discovery_on_start(profile_dir: &Path) -> Result<(), String> {
    let Some(endpoints) = resolve_network_endpoints(profile_dir)? else {
        return Ok(());
    };
    ensure_discovery(profile_dir, &endpoints).map(|_| ())
}

fn parse_jwk_entry(raw: &Value) -> Option<JwkEntry> {
    let obj = raw.as_object()?;
    let kty = obj.get("kty")?.as_str()?;
    let kid = match obj.get("kid") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str()?.to_owned()),
    };
    let alg = match obj.get("alg") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str()?.to_owned()),
    };
    let use_ = match obj.get("use") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_str()?.to_owned()),
    };
    let key_ops = match obj.get("key_ops") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let arr = v.as_array()?;
            let mut ops = Vec::with_capacity(arr.len());
            for item in arr {
                ops.push(item.as_str()?.to_owned());
            }
            Some(ops)
        }
    };
    let material = match kty {
        "RSA" => {
            let n = URL_SAFE_NO_PAD.decode(obj.get("n")?.as_str()?).ok()?;
            let e = URL_SAFE_NO_PAD.decode(obj.get("e")?.as_str()?).ok()?;
            if n.is_empty() || e.is_empty() {
                return None;
            }
            JwkKeyMaterial::Rsa { n, e }
        }
        "EC" => {
            if obj.get("crv")?.as_str()? != "P-256" {
                return None;
            }
            let x = URL_SAFE_NO_PAD.decode(obj.get("x")?.as_str()?).ok()?;
            let y = URL_SAFE_NO_PAD.decode(obj.get("y")?.as_str()?).ok()?;
            if x.len() != 32 || y.len() != 32 {
                return None;
            }
            let mut uncompressed = [0u8; 65];
            uncompressed[0] = 0x04;
            uncompressed[1..33].copy_from_slice(&x);
            uncompressed[33..65].copy_from_slice(&y);
            JwkKeyMaterial::EcP256 { uncompressed }
        }
        _ => return None,
    };
    Some(JwkEntry {
        kid,
        alg,
        use_,
        key_ops,
        material,
    })
}

fn fetch_jwks(
    profile_dir: &Path,
    endpoints: &Endpoints,
    force: bool,
    now_ms: i64,
) -> Result<(Vec<JwkEntry>, bool), String> {
    if !force {
        if let Some(cached) = runtime::with_runtime(profile_dir, |rt| {
            rt.jwks
                .as_ref()
                .filter(|c| now_ms.saturating_sub(c.fetched_at_ms) <= JWKS_TTL_MS)
                .map(|c| c.keys.clone())
        })? {
            return Ok((cached, false));
        }
    }
    let discovery = ensure_discovery(profile_dir, endpoints)?;
    let body = run_async(async {
        let client = build_client(HTTP_CONTROL_TIMEOUT)?;
        let resp = client
            .get(&discovery.jwks_uri)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| MSG_UNREACHABLE.to_owned())?;
        if !resp.status().is_success() {
            return Err(MSG_BAD_TOKEN.to_owned());
        }
        read_bounded(resp, MAX_CONTROL_HTTP_BYTES, HTTP_CONTROL_TIMEOUT, MSG_BAD_TOKEN).await
    })?;
    let parsed: Value = serde_json::from_slice(&body).map_err(|_| MSG_BAD_TOKEN.to_owned())?;
    let raw_keys = parsed["keys"]
        .as_array()
        .ok_or_else(|| MSG_BAD_TOKEN.to_owned())?;
    let keys: Vec<JwkEntry> = raw_keys.iter().filter_map(parse_jwk_entry).collect();
    runtime::with_runtime(profile_dir, |rt| {
        let now = runtime::effective_now_ms(rt);
        rt.jwks = Some(JwksCache {
            keys: keys.clone(),
            fetched_at_ms: now,
        });
    })?;
    Ok((keys, true))
}

fn jwk_matches(entry: &JwkEntry, alg: &str, kid: Option<&str>) -> bool {
    if entry.use_.as_deref().is_some_and(|u| u != "sig") {
        return false;
    }
    if entry
        .key_ops
        .as_ref()
        .is_some_and(|ops| !ops.iter().any(|op| op == "verify"))
    {
        return false;
    }
    if entry.alg.as_deref().is_some_and(|a| a != alg) {
        return false;
    }
    if let Some(expected_kid) = kid {
        if entry.kid.as_deref() != Some(expected_kid) {
            return false;
        }
    }
    match alg {
        "RS256" | "PS256" => matches!(entry.material, JwkKeyMaterial::Rsa { .. }),
        "ES256" => matches!(entry.material, JwkKeyMaterial::EcP256 { .. }),
        _ => false,
    }
}

fn verify_jws_with_key(entry: &JwkEntry, alg: &str, signing_input: &[u8], sig: &[u8]) -> bool {
    match (alg, &entry.material) {
        ("RS256", JwkKeyMaterial::Rsa { n, e }) => RsaPublicKeyComponents { n, e }
            .verify(&RSA_PKCS1_2048_8192_SHA256, signing_input, sig)
            .is_ok(),
        ("PS256", JwkKeyMaterial::Rsa { n, e }) => RsaPublicKeyComponents { n, e }
            .verify(&RSA_PSS_2048_8192_SHA256, signing_input, sig)
            .is_ok(),
        ("ES256", JwkKeyMaterial::EcP256 { uncompressed }) => {
            sig.len() == 64
                && UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, uncompressed.as_slice())
                    .verify(signing_input, sig)
                    .is_ok()
        }
        _ => false,
    }
}

struct VerifiedClaims {
    sub: String,
    email: String,
    client_id: String,
    scope: String,
    exp_ms: i64,
}

fn numeric_claim_ms(val: &Value) -> Option<i64> {
    let sec = val.as_f64()?;
    if !sec.is_finite() || !(0.0..=9_000_000_000_000.0).contains(&sec) {
        return None;
    }
    Some((sec * 1000.0).round() as i64)
}

fn verify_jwt(
    profile_dir: &Path,
    endpoints: &Endpoints,
    token: &str,
    expected_audience: &str,
    expected_nonce: Option<&str>,
    now_ms: i64,
) -> Result<VerifiedClaims, String> {
    if token.is_empty() || token.len() > MAX_JWT_LEN {
        return Err(MSG_BAD_TOKEN.to_owned());
    }
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(MSG_BAD_TOKEN.to_owned());
    };
    if header_b64.is_empty() || payload_b64.is_empty() || sig_b64.is_empty() {
        return Err(MSG_BAD_TOKEN.to_owned());
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| MSG_BAD_TOKEN.to_owned())?;
    let header: Value =
        serde_json::from_slice(&header_bytes).map_err(|_| MSG_BAD_TOKEN.to_owned())?;
    let header_obj = header.as_object().ok_or_else(|| MSG_BAD_TOKEN.to_owned())?;
    if header_obj.contains_key("crit") {
        return Err(MSG_BAD_TOKEN.to_owned());
    }
    let alg = header_obj
        .get("alg")
        .and_then(Value::as_str)
        .filter(|a| matches!(*a, "RS256" | "PS256" | "ES256"))
        .ok_or_else(|| MSG_BAD_TOKEN.to_owned())?;
    let kid = match header_obj.get("kid") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MSG_BAD_TOKEN.to_owned())?,
        ),
    };

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| MSG_BAD_TOKEN.to_owned())?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| MSG_BAD_TOKEN.to_owned())?;
    let payload: Value =
        serde_json::from_slice(&payload_bytes).map_err(|_| MSG_BAD_TOKEN.to_owned())?;
    if !payload.is_object() {
        return Err(MSG_BAD_TOKEN.to_owned());
    }

    let signing_input = format!("{header_b64}.{payload_b64}");
    let (keys, fetched_fresh) = fetch_jwks(profile_dir, endpoints, false, now_ms)?;
    let mut matching: Vec<&JwkEntry> = keys
        .iter()
        .filter(|entry| jwk_matches(entry, alg, kid))
        .collect();
    let verified = if !matching.is_empty() {
        matching
            .iter()
            .any(|entry| verify_jws_with_key(entry, alg, signing_input.as_bytes(), &sig_bytes))
    } else if !fetched_fresh {
        let (refreshed, _) = fetch_jwks(profile_dir, endpoints, true, now_ms)?;
        matching = refreshed
            .iter()
            .filter(|entry| jwk_matches(entry, alg, kid))
            .collect();
        matching
            .iter()
            .any(|entry| verify_jws_with_key(entry, alg, signing_input.as_bytes(), &sig_bytes))
    } else {
        false
    };
    if !verified {
        return Err(MSG_BAD_TOKEN.to_owned());
    }

    if payload["iss"].as_str() != Some(endpoints.issuer.as_str()) {
        return Err(MSG_BAD_TOKEN.to_owned());
    }
    let sub = payload["sub"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MSG_BAD_TOKEN.to_owned())?
        .to_owned();

    let aud_ok = match &payload["aud"] {
        Value::String(s) => s == expected_audience,
        Value::Array(arr) => {
            let contains = arr
                .iter()
                .any(|item| item.as_str() == Some(expected_audience));
            let azp_ok = arr.len() <= 1 || payload["azp"].as_str() == Some(expected_audience);
            contains && azp_ok
        }
        _ => false,
    };
    if !aud_ok {
        return Err(MSG_BAD_TOKEN.to_owned());
    }

    let exp_ms = numeric_claim_ms(&payload["exp"]).ok_or_else(|| MSG_BAD_TOKEN.to_owned())?;
    let iat_ms = numeric_claim_ms(&payload["iat"]).ok_or_else(|| MSG_BAD_TOKEN.to_owned())?;
    if exp_ms <= now_ms.saturating_sub(CLOCK_TOLERANCE_MS)
        || iat_ms > now_ms.saturating_add(CLOCK_TOLERANCE_MS)
    {
        return Err(MSG_BAD_TOKEN.to_owned());
    }
    if let Some(nbf) = payload.get("nbf").filter(|v| !v.is_null()) {
        let nbf_ms = numeric_claim_ms(nbf).ok_or_else(|| MSG_BAD_TOKEN.to_owned())?;
        if nbf_ms > now_ms.saturating_add(CLOCK_TOLERANCE_MS) {
            return Err(MSG_BAD_TOKEN.to_owned());
        }
    }
    if let Some(nonce) = expected_nonce {
        if payload["nonce"].as_str() != Some(nonce) {
            return Err(MSG_BAD_TOKEN.to_owned());
        }
    }

    Ok(VerifiedClaims {
        sub,
        email: payload["email"].as_str().unwrap_or("").to_owned(),
        client_id: payload["client_id"].as_str().unwrap_or("").to_owned(),
        scope: payload["scope"].as_str().unwrap_or("").to_owned(),
        exp_ms,
    })
}

fn parse_ascii_digits(bytes: &[u8], range: std::ops::Range<usize>) -> Option<i64> {
    let slice = bytes.get(range)?;
    if !slice.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(slice).ok()?.parse().ok()
}

fn parse_iso_timestamp_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 || !s.ends_with('Z') {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || bytes.get(10) != Some(&b'T')
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let year = parse_ascii_digits(bytes, 0..4)?;
    let month = parse_ascii_digits(bytes, 5..7)?;
    let day = parse_ascii_digits(bytes, 8..10)?;
    let hour = parse_ascii_digits(bytes, 11..13)?;
    let min = parse_ascii_digits(bytes, 14..16)?;
    let sec = parse_ascii_digits(bytes, 17..19)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let total_secs = days * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(total_secs * 1000)
}

fn parse_earliest_refresh_ms(val: Option<&Value>) -> i64 {
    let Some(val) = val else {
        return 0;
    };
    if let Some(sec) = val.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
        return if sec < 10_000_000_000.0 {
            (sec * 1000.0).round() as i64
        } else {
            sec.round() as i64
        };
    }
    if let Some(raw) = val.as_str() {
        return parse_iso_timestamp_ms(raw).unwrap_or(0);
    }
    0
}

pub(crate) fn expires_at_ms(val: Option<&Value>) -> i64 {
    let Some(val) = val else {
        return 0;
    };
    if let Some(n) = val.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
        return if n < 10_000_000_000.0 {
            (n * 1000.0).round() as i64
        } else {
            n.round() as i64
        };
    }
    if let Some(raw) = val.as_str() {
        return parse_iso_timestamp_ms(raw).unwrap_or(0);
    }
    0
}

pub(crate) enum TokenGrant<'a> {
    AuthorizationCode {
        code: &'a str,
        code_verifier: &'a str,
        redirect_uri: &'a str,
    },
    RefreshToken {
        refresh_token: &'a str,
    },
}

pub(crate) struct ExpectedTokenContext<'a> {
    pub client_id: &'a str,
    pub subject: Option<&'a str>,
    pub email: &'a str,
    pub id_token: &'a str,
    pub nonce: Option<&'a str>,
}

pub(crate) fn exchange_tokens(
    profile_dir: &Path,
    grant: TokenGrant<'_>,
    expected: ExpectedTokenContext<'_>,
) -> Result<VerifiedLogin, TokenExchangeError> {
    let endpoints = resolve_network_endpoints(profile_dir)
        .map_err(TokenExchangeError::Message)?
        .ok_or_else(|| TokenExchangeError::Message(MSG_UNREACHABLE.to_owned()))?;

    let mut form_pairs: Vec<(&str, &str)> = match &grant {
        TokenGrant::AuthorizationCode {
            code,
            code_verifier,
            redirect_uri,
        } => vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", code_verifier),
            ("redirect_uri", redirect_uri),
        ],
        TokenGrant::RefreshToken { refresh_token } => {
            vec![("grant_type", "refresh_token"), ("refresh_token", refresh_token)]
        }
    };
    form_pairs.push(("client_id", expected.client_id));
    form_pairs.push(("resource", endpoints.resource.as_str()));
    let encoded_form = {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in form_pairs {
            ser.append_pair(k, v);
        }
        SecretString::new(ser.finish())
    };

    let (status, req_ids, bytes) = run_async(async {
        let client = build_client(HTTP_CONTROL_TIMEOUT)?;
        let resp = client
            .post(&endpoints.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .body(encoded_form.as_str().to_owned())
            .send()
            .await
            .map_err(|_| MSG_UNREACHABLE.to_owned())?;
        let status = resp.status().as_u16();
        let openai = header_str(resp.headers(), "openai-request-id");
        let fallback = header_str(resp.headers(), "x-request-id");
        let bytes = read_bounded(
            resp,
            MAX_CONTROL_HTTP_BYTES,
            HTTP_CONTROL_TIMEOUT,
            "ChatGPT returned an invalid token response. Sign in again.",
        )
        .await?;
        Ok((status, (openai, fallback), bytes))
    })
    .map_err(TokenExchangeError::Message)?;

    let data: Value = serde_json::from_slice(&bytes).map_err(|_| {
        TokenExchangeError::Message(
            "ChatGPT returned an invalid token response. Sign in again.".to_owned(),
        )
    })?;
    if !(200..300).contains(&status) {
        let pe = provider::chatgpt_http_error(
            Some(&data),
            status,
            provider::RequestIds {
                openai: req_ids.0.as_deref(),
                fallback: req_ids.1.as_deref(),
            },
        );
        return Err(TokenExchangeError::Provider(Box::new(pe)));
    }

    let raw_scope = data["scope"].as_str().ok_or_else(|| {
        TokenExchangeError::Message(
            "ChatGPT returned incomplete credentials. Sign in again.".to_owned(),
        )
    })?;
    let mut scopes = Vec::new();
    let mut seen_scopes = HashSet::new();
    for piece in raw_scope.split_whitespace() {
        if seen_scopes.insert(piece) {
            scopes.push(piece.to_owned());
        }
    }
    let has_plan = scopes.iter().any(|s| s == "resource.invoke")
        && scopes.iter().any(|s| s == "chatgpt.tokens.use.direct");

    let access_token_raw = data["access_token"].as_str().unwrap_or("");
    let has_access_field = data
        .get("access_token")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
    let expires_in = data["expires_in"].as_f64().unwrap_or(0.0);
    if (has_plan || has_access_field)
        && (!data["token_type"]
            .as_str()
            .is_some_and(|t| t.eq_ignore_ascii_case("bearer"))
            || access_token_raw.is_empty()
            || !expires_in.is_finite()
            || expires_in <= 0.0)
    {
        return Err(TokenExchangeError::Message(
            "ChatGPT returned incomplete credentials. Sign in again.".to_owned(),
        ));
    }

    let now_ms = runtime::with_runtime(profile_dir, |rt| runtime::effective_now_ms(rt))
        .map_err(TokenExchangeError::Message)?;

    let id_token_raw = data["id_token"].as_str().filter(|s| !s.is_empty());
    let identity = match id_token_raw {
        Some(tok) => Some(
            verify_jwt(
                profile_dir,
                &endpoints,
                tok,
                expected.client_id,
                expected.nonce,
                now_ms,
            )
            .map_err(TokenExchangeError::Message)?,
        ),
        None => None,
    };
    if expected.nonce.is_some() && identity.is_none() {
        return Err(TokenExchangeError::Message(
            "ChatGPT did not return the required identity token.".to_owned(),
        ));
    }
    if let (Some(exp_sub), Some(id_claims)) = (expected.subject, identity.as_ref()) {
        if id_claims.sub != exp_sub {
            return Err(TokenExchangeError::Message(
                "ChatGPT returned a different account. The original connection was preserved."
                    .to_owned(),
            ));
        }
    }

    let subject = identity
        .as_ref()
        .map(|c| c.sub.clone())
        .or_else(|| expected.subject.map(str::to_owned))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            TokenExchangeError::Message(
                "ChatGPT did not return the required identity token.".to_owned(),
            )
        })?;

    let access_claims = if !access_token_raw.is_empty() {
        let claims = verify_jwt(
            profile_dir,
            &endpoints,
            access_token_raw,
            &endpoints.resource,
            None,
            now_ms,
        )
        .map_err(TokenExchangeError::Message)?;
        if claims.sub != subject || claims.client_id != expected.client_id {
            return Err(TokenExchangeError::Message(
                "ChatGPT access token does not match this registration.".to_owned(),
            ));
        }
        let signed_scopes: HashSet<&str> = claims.scope.split_whitespace().collect();
        if claims.scope.is_empty() || scopes.iter().any(|s| !signed_scopes.contains(s.as_str())) {
            return Err(TokenExchangeError::Message(
                "ChatGPT granted scopes did not match the signed token.".to_owned(),
            ));
        }
        Some(claims)
    } else {
        None
    };

    let expires_at = if let Some(ac) = access_claims.as_ref() {
        let ttl_end = now_ms.saturating_add((expires_in * 1000.0).round() as i64);
        ttl_end.min(ac.exp_ms)
    } else {
        identity.as_ref().map_or(0, |id| id.exp_ms)
    };
    let earliest_refresh_at = parse_earliest_refresh_ms(data.get("earliest_refresh_at"));
    let refresh_token = data["refresh_token"].as_str().unwrap_or("").to_owned();
    let final_id_token = id_token_raw.unwrap_or(expected.id_token).to_owned();
    let email = identity
        .as_ref()
        .map(|c| c.email.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(expected.email)
        .to_owned();

    Ok(VerifiedLogin {
        client_id: expected.client_id.to_owned(),
        subject,
        issuer: endpoints.issuer,
        email,
        access_token: SecretString::new(access_token_raw.to_owned()),
        refresh_token: SecretString::new(refresh_token),
        id_token: SecretString::new(final_id_token),
        scopes,
        expires_at,
        earliest_refresh_at,
    })
}

pub(crate) fn registration_value(
    id: &str,
    login: &VerifiedLogin,
    background_consent: bool,
    welcomed: bool,
) -> Value {
    json!({
        "id": id,
        "clientId": login.client_id,
        "subject": login.subject,
        "issuer": login.issuer,
        "email": login.email,
        "accessToken": login.access_token.as_str(),
        "refreshToken": login.refresh_token.as_str(),
        "idToken": login.id_token.as_str(),
        "scopes": login.scopes,
        "expiresAt": login.expires_at,
        "earliestRefreshAt": login.earliest_refresh_at,
        "connected": true,
        "backgroundConsent": background_consent,
        "welcomed": welcomed,
    })
}

fn clear_registration_tokens_in_store(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    reg_id: &str,
) -> Result<(), String> {
    let mut data = runtime::read_chatgpt_store(host)?;
    if let Some(regs) = data["registrations"].as_array_mut() {
        if let Some(reg) = regs.iter_mut().find(|r| r["id"].as_str() == Some(reg_id)) {
            if let Some(obj) = reg.as_object_mut() {
                obj.remove("accessToken");
                obj.remove("refreshToken");
                obj.remove("idToken");
                obj.remove("expiresAt");
                obj.remove("earliestRefreshAt");
                obj.insert("scopes".into(), json!([]));
                obj.insert("connected".into(), json!(false));
                obj.insert("backgroundConsent".into(), json!(false));
            }
        }
    }
    runtime::write_chatgpt_store(host, &data)?;
    runtime::with_runtime(profile_dir, |rt| {
        rt.ended.insert(reg_id.to_owned());
        rt.bump_version(reg_id);
        rt.request_epoch += 1;
        rt.model_catalogs.remove(reg_id);
    })?;
    Ok(())
}

fn commit_refreshed_tokens_to_store(
    host: &mut dyn SpokeHost,
    reg_id: &str,
    login: &VerifiedLogin,
) -> Result<(), String> {
    let mut data = runtime::read_chatgpt_store(host)?;
    if let Some(regs) = data["registrations"].as_array_mut() {
        if let Some(slot) = regs.iter_mut().find(|r| r["id"].as_str() == Some(reg_id)) {
            let bg = slot["backgroundConsent"] == true;
            let welcomed = slot["welcomed"] == true;
            *slot = registration_value(reg_id, login, bg, welcomed);
        }
    }
    runtime::write_chatgpt_store(host, &data)
}

struct RefreshParams<'a> {
    reg_id: &'a str,
    client_id: &'a str,
    subject: &'a str,
    email: &'a str,
    refresh_token: &'a str,
    id_token: &'a str,
    generation: u64,
}

fn run_single_flight_refresh(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    params: RefreshParams<'_>,
) -> Result<VerifiedLogin, String> {
    let reg_id = params.reg_id;
    let generation = params.generation;
    let (inflight, is_leader) = runtime::with_runtime(profile_dir, |rt| {
        if let Some(existing) = rt.refreshing.get(reg_id) {
            (Arc::clone(existing), false)
        } else {
            let created = Arc::new(RefreshInflight::new());
            rt.refreshing
                .insert(reg_id.to_owned(), Arc::clone(&created));
            (created, true)
        }
    })?;

    if !is_leader {
        return match inflight.wait() {
            Some(RefreshOutcome::Ok(login)) => Ok(login),
            Some(RefreshOutcome::Terminal(message) | RefreshOutcome::Transient(message)) => {
                Err(message)
            }
            None => Err(MSG_UNREACHABLE.to_owned()),
        };
    }

    let result = exchange_tokens(
        profile_dir,
        TokenGrant::RefreshToken {
            refresh_token: params.refresh_token,
        },
        ExpectedTokenContext {
            client_id: params.client_id,
            subject: Some(params.subject),
            email: params.email,
            id_token: params.id_token,
            nonce: None,
        },
    );

    let outcome = match result {
        Ok(login) => RefreshOutcome::Ok(login),
        Err(err) => {
            let code = err.code().unwrap_or("").to_owned();
            let message = err.message().to_owned();
            if TERMINAL_REFRESH_CODES.contains(&code.as_str()) {
                RefreshOutcome::Terminal(message)
            } else {
                RefreshOutcome::Transient(message)
            }
        }
    };

    inflight.finish(outcome.clone());
    runtime::with_runtime(profile_dir, |rt| {
        if rt
            .refreshing
            .get(reg_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, &inflight))
        {
            rt.refreshing.remove(reg_id);
        }
    })?;

    match outcome {
        RefreshOutcome::Ok(login) => {
            let same_gen = runtime::with_runtime(profile_dir, |rt| {
                rt.version_of(reg_id) == generation
                    && !rt.ended.contains(reg_id)
                    && !rt.signing_out.contains(reg_id)
            })?;
            if same_gen {
                commit_refreshed_tokens_to_store(host, reg_id, &login)?;
            } else {
                return Err(MSG_ABORTED.to_owned());
            }
            Ok(login)
        }
        RefreshOutcome::Terminal(message) => {
            let same_gen =
                runtime::with_runtime(profile_dir, |rt| rt.version_of(reg_id) == generation)?;
            if same_gen {
                let _ = clear_registration_tokens_in_store(host, profile_dir, reg_id);
            }
            Err(message)
        }
        RefreshOutcome::Transient(message) => Err(message),
    }
}

pub(crate) fn acquire_lease(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    automatic: bool,
) -> Result<Lease, String> {
    let data = runtime::read_chatgpt_store(host)?;
    let active_id = data["activeId"].as_str().unwrap_or("").to_owned();
    let reg = data["registrations"]
        .as_array()
        .and_then(|regs| {
            regs.iter()
                .find(|r| !active_id.is_empty() && r["id"].as_str() == Some(&active_id))
        })
        .cloned();

    let Some(reg) = reg else {
        return Err("Continue with ChatGPT in AI settings to connect your account.".to_owned());
    };

    let (ended, signing_out, paused, epoch, generation, now_ms) =
        runtime::with_runtime(profile_dir, |rt| {
            (
                rt.ended.contains(&active_id),
                rt.signing_out.contains(&active_id),
                rt.paused.contains(&active_id),
                rt.request_epoch,
                rt.version_of(&active_id),
                runtime::effective_now_ms(rt),
            )
        })?;

    if reg["connected"] != true || ended || signing_out {
        return Err("Continue with ChatGPT in AI settings to connect your account.".to_owned());
    }
    if !runtime::plan_enabled(&reg) {
        return Err("ChatGPT plan usage is disabled. Enable plan usage in AI settings.".to_owned());
    }
    if automatic && reg["backgroundConsent"] != true {
        return Err(
            "ChatGPT background AI is off. Explicitly allow background processing in AI settings first."
                .to_owned(),
        );
    }
    if paused {
        return Err(
            "ChatGPT usage is paused after reaching a limit. Open Manage usage, then explicitly retry in AI settings."
                .to_owned(),
        );
    }

    let refresh_tok = SecretString::new(reg["refreshToken"].as_str().unwrap_or("").to_owned());
    let exp_ms = expires_at_ms(reg.get("expiresAt"));
    let earliest_refresh = parse_earliest_refresh_ms(reg.get("earliestRefreshAt"));

    let (access_token, final_exp, has_plan) =
        if !refresh_tok.is_empty() && exp_ms <= now_ms.saturating_add(REFRESH_WINDOW_MS) && now_ms >= earliest_refresh {
            let client_id = reg["clientId"].as_str().unwrap_or("");
            let subject = reg["subject"].as_str().unwrap_or("");
            let email = reg["email"].as_str().unwrap_or("");
            let id_tok = SecretString::new(reg["idToken"].as_str().unwrap_or("").to_owned());
            let next = run_single_flight_refresh(
                host,
                profile_dir,
                RefreshParams {
                    reg_id: &active_id,
                    client_id,
                    subject,
                    email,
                    refresh_token: refresh_tok.as_str(),
                    id_token: id_tok.as_str(),
                    generation,
                },
            )?;
            let plan = next.scopes.iter().any(|s| s == "resource.invoke")
                && next.scopes.iter().any(|s| s == "chatgpt.tokens.use.direct");
            (next.access_token, next.expires_at, plan)
        } else {
            (
                SecretString::new(reg["accessToken"].as_str().unwrap_or("").to_owned()),
                exp_ms,
                runtime::plan_enabled(&reg),
            )
        };

    let lease = Lease {
        reg_id: active_id,
        access_token,
        epoch,
        generation,
    };
    lease.check(profile_dir)?;

    let now_after = runtime::with_runtime(profile_dir, |rt| runtime::effective_now_ms(rt))?;
    if lease.access_token.is_empty() || final_exp <= now_after {
        return Err("ChatGPT access expired. Retry later or sign in again.".to_owned());
    }
    if !has_plan {
        return Err("ChatGPT plan permission is missing. Enable plan usage in AI settings.".to_owned());
    }
    Ok(lease)
}

fn pause_registration_on_provider_err(
    profile_dir: &Path,
    reg_id: &str,
    err: &provider::ProviderError,
) {
    if err.pause_usage() {
        let _ = runtime::with_runtime(profile_dir, |rt| {
            rt.paused.insert(reg_id.to_owned());
        });
    }
}

fn fetch_model_catalog(
    profile_dir: &Path,
    lease: &Lease,
    force: bool,
) -> Result<Vec<ModelChoice>, String> {
    let now_ms = runtime::with_runtime(profile_dir, |rt| runtime::effective_now_ms(rt))?;
    if !force {
        if let Some(cached) = runtime::with_runtime(profile_dir, |rt| {
            rt.model_catalogs
                .get(&lease.reg_id)
                .filter(|c| now_ms.saturating_sub(c.fetched_at_ms) < MODEL_CACHE_TTL_MS)
                .map(|c| c.choices.clone())
        })? {
            return Ok(cached);
        }
    }

    let endpoints = resolve_network_endpoints(profile_dir)?
        .ok_or_else(|| "ChatGPT model catalog could not be reached offline.".to_owned())?;
    lease.check(profile_dir)?;
    let url = format!("{}/models", endpoints.api_base.trim_end_matches('/'));
    let (status, req_ids, bytes) = run_async(async {
        let client = build_client(HTTP_CONTROL_TIMEOUT)?;
        let resp = client
            .get(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", lease.access_token.as_str()),
            )
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| {
                "ChatGPT connection was interrupted. Retry when ready; no other provider was used."
                    .to_owned()
            })?;
        let status = resp.status().as_u16();
        let openai = header_str(resp.headers(), "openai-request-id");
        let fallback = header_str(resp.headers(), "x-request-id");
        let bytes = read_bounded(
            resp,
            MAX_CONTROL_HTTP_BYTES,
            HTTP_CONTROL_TIMEOUT,
            "ChatGPT returned an invalid model catalog. Retry later.",
        )
        .await?;
        Ok((status, (openai, fallback), bytes))
    })?;
    lease.check(profile_dir)?;

    if !(200..300).contains(&status) {
        let payload = serde_json::from_slice::<Value>(&bytes).ok();
        let err = provider::chatgpt_http_error(
            payload.as_ref(),
            status,
            provider::RequestIds {
                openai: req_ids.0.as_deref(),
                fallback: req_ids.1.as_deref(),
            },
        );
        pause_registration_on_provider_err(profile_dir, &lease.reg_id, &err);
        return Err(err.message);
    }

    let payload: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "ChatGPT returned an invalid model catalog. Retry later.".to_owned())?;
    let models = payload["models"]
        .as_array()
        .ok_or_else(|| "ChatGPT returned an invalid model catalog. Retry later.".to_owned())?;

    let mut choices = Vec::new();
    let mut seen = HashSet::new();
    for row in models {
        if row["visibility"].as_str() != Some("list") {
            continue;
        }
        let Some(slug) = row["slug"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !seen.insert(slug.to_owned()) {
            continue;
        }
        let name = row["display_name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(slug)
            .to_owned();
        choices.push(ModelChoice {
            id: slug.to_owned(),
            name,
        });
    }

    runtime::with_runtime(profile_dir, |rt| {
        let now = runtime::effective_now_ms(rt);
        rt.model_catalogs.insert(
            lease.reg_id.clone(),
            CachedModels {
                fetched_at_ms: now,
                choices: choices.clone(),
            },
        );
    })?;

    Ok(choices)
}

pub(crate) fn list_models(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
) -> Result<(Vec<String>, Vec<Value>), String> {
    let lease = acquire_lease(host, profile_dir, false)?;
    let rows = fetch_model_catalog(profile_dir, &lease, true)?;
    let models: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let choices: Vec<Value> = rows
        .iter()
        .map(|r| json!({ "id": r.id, "name": r.name }))
        .collect();
    Ok((models, choices))
}

pub(crate) fn execute_responses(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    permit: &consent::Permit,
    automatic: bool,
    model: &str,
    messages: &[(&str, &str)],
) -> Result<String, String> {
    let lease = acquire_lease(host, profile_dir, automatic)?;
    let catalog = fetch_model_catalog(profile_dir, &lease, false)?;
    lease.check(profile_dir)?;
    permit
        .check(false, || runtime::consent_snapshot(host, profile_dir))
        .map_err(|e| e.message)?;

    if model.is_empty() || !catalog.iter().any(|row| row.id == model) {
        return Err(
            "Fetch ChatGPT models in AI settings and choose one available to this account."
                .to_owned(),
        );
    }

    let endpoints = resolve_network_endpoints(profile_dir)?
        .ok_or_else(|| "ChatGPT could not be reached in offline setup mode.".to_owned())?;
    let mut input_items = Vec::with_capacity(messages.len());
    for &(role, content) in messages {
        let mapped_role = match role {
            "system" => "developer",
            "developer" | "user" | "assistant" => role,
            _ => return Err("This ChatGPT adapter supports text messages only.".to_owned()),
        };
        input_items.push(json!({
            "role": mapped_role,
            "content": content,
        }));
    }
    let body = json!({
        "model": model,
        "input": input_items,
        "store": false,
        "stream": true,
    });
    let payload_bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    let url = format!("{}/responses", endpoints.api_base.trim_end_matches('/'));

    let host_ref: &dyn SpokeHost = host;
    let recheck = || -> Result<(), Error> {
        lease.check(profile_dir).map_err(Error::new)?;
        permit.check(false, || runtime::consent_snapshot(host_ref, profile_dir))
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    rt.block_on(async {
        let client = build_client(HTTP_SSE_REQUEST_TIMEOUT)?;
        let mut resp = client
            .post(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", lease.access_token.as_str()),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .body(payload_bytes)
            .send()
            .await
            .map_err(|_| {
                lease.check(profile_dir).err().unwrap_or_else(|| {
                    "ChatGPT connection was interrupted. Retry when ready; no other provider was used."
                        .to_owned()
                })
            })?;

        lease.check(profile_dir)?;
        permit
            .check(false, || runtime::consent_snapshot(host_ref, profile_dir))
            .map_err(|e| e.message)?;

        let status = resp.status().as_u16();
        let openai = header_str(resp.headers(), "openai-request-id");
        let fallback = header_str(resp.headers(), "x-request-id");
        let content_type = header_str(resp.headers(), "content-type");
        let ids = provider::RequestIds {
            openai: openai.as_deref(),
            fallback: fallback.as_deref(),
        };

        if !(200..300).contains(&status) {
            let err_bytes = read_bounded(
                resp,
                MAX_CONTROL_HTTP_BYTES,
                HTTP_CONTROL_TIMEOUT,
                "ChatGPT response exceeded the error limit.",
            )
            .await
            .unwrap_or_default();
            let payload = serde_json::from_slice::<Value>(&err_bytes).ok();
            let err = provider::chatgpt_http_error(payload.as_ref(), status, ids);
            pause_registration_on_provider_err(profile_dir, &lease.reg_id, &err);
            return Err(err.message);
        }

        let mut stream =
            provider::Stream::start(true, content_type.as_deref()).map_err(|e| e.message)?;
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut total_bytes: usize = 0;
        let mut event_data_lines: Vec<String> = Vec::new();
        let mut output = String::new();
        let mut completed = false;

        let process_frame = |lines: &mut Vec<String>,
                             stream: &mut provider::Stream,
                             output: &mut String,
                             completed: &mut bool|
         -> Result<(), String> {
            if lines.is_empty() {
                return Ok(());
            }
            let frame_data = lines.join("\n");
            lines.clear();
            match stream.event(
                &frame_data,
                status,
                ids,
                Some(MAX_SSE_TOTAL_BYTES),
                recheck,
            ) {
                Ok(provider::StreamEvent::Continue) => Ok(()),
                Ok(provider::StreamEvent::Delta(delta)) => {
                    output.push_str(&delta);
                    Ok(())
                }
                Ok(provider::StreamEvent::Completed) => {
                    *completed = true;
                    Ok(())
                }
                Err(provider::StreamFailure::Provider(err)) => {
                    pause_registration_on_provider_err(profile_dir, &lease.reg_id, &err);
                    Err(err.message)
                }
                Err(provider::StreamFailure::Policy(err)) => Err(err.message),
            }
        };

        while !completed {
            let chunk_res = tokio::time::timeout(HTTP_SSE_CHUNK_TIMEOUT, resp.chunk())
                .await
                .map_err(|_| {
                    lease.check(profile_dir).err().unwrap_or_else(|| {
                        "ChatGPT connection was interrupted. Retry when ready; no other provider was used."
                            .to_owned()
                    })
                })?
                .map_err(|_| {
                    lease.check(profile_dir).err().unwrap_or_else(|| {
                        "ChatGPT connection was interrupted. Retry when ready; no other provider was used."
                            .to_owned()
                    })
                })?;

            lease.check(profile_dir)?;
            permit
                .check(false, || runtime::consent_snapshot(host_ref, profile_dir))
                .map_err(|e| e.message)?;

            let Some(chunk) = chunk_res else {
                if !raw_buf.is_empty() {
                    let tail = raw_buf.strip_suffix(b"\r").unwrap_or(&raw_buf);
                    let line = std::str::from_utf8(tail).map_err(|_| {
                        "ChatGPT returned a malformed stream event.".to_owned()
                    })?;
                    if let Some(rest) = line.strip_prefix("data:") {
                        event_data_lines.push(rest.trim_start().to_owned());
                    }
                    raw_buf.clear();
                }
                process_frame(
                    &mut event_data_lines,
                    &mut stream,
                    &mut output,
                    &mut completed,
                )?;
                break;
            };

            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > MAX_SSE_TOTAL_BYTES {
                return Err("AI response exceeds the output limit".to_owned());
            }
            raw_buf.extend_from_slice(&chunk);
            if raw_buf.len() > MAX_SSE_BUFFER_BYTES {
                return Err("ChatGPT stream event exceeded the local size limit.".to_owned());
            }

            let mut consumed = 0usize;
            while let Some(rel_nl) = raw_buf[consumed..].iter().position(|&b| b == b'\n') {
                let end = consumed + rel_nl;
                let line_bytes = &raw_buf[consumed..end];
                let trimmed = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);
                let line = std::str::from_utf8(trimmed).map_err(|_| {
                    "ChatGPT returned a malformed stream event.".to_owned()
                })?;
                consumed = end + 1;
                if line.is_empty() {
                    process_frame(
                        &mut event_data_lines,
                        &mut stream,
                        &mut output,
                        &mut completed,
                    )?;
                    if completed {
                        break;
                    }
                } else if let Some(rest) = line.strip_prefix("data:") {
                    event_data_lines.push(rest.trim_start().to_owned());
                }
            }
            if consumed > 0 {
                raw_buf.drain(..consumed);
            }
        }

        stream.finish().map_err(|e| e.message)?;
        lease.check(profile_dir)?;
        permit
            .check(false, || runtime::consent_snapshot(host_ref, profile_dir))
            .map_err(|e| e.message)?;
        Ok(output)
    })
}

pub(crate) fn wait_inflight_refresh(profile_dir: &Path, reg_id: &str) -> Option<RefreshOutcome> {
    let inflight =
        runtime::with_runtime(profile_dir, |rt| rt.refreshing.get(reg_id).cloned()).ok()??;
    inflight.wait()
}

pub(crate) fn revoke_refresh_token(
    profile_dir: &Path,
    client_id: &str,
    refresh_token: &str,
) -> bool {
    if refresh_token.is_empty() {
        return true;
    }
    let Ok(Some(endpoints)) = resolve_network_endpoints(profile_dir) else {
        return false;
    };
    let Ok(discovery) = ensure_discovery(profile_dir, &endpoints) else {
        return false;
    };
    let encoded_form = {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        ser.append_pair("token", refresh_token)
            .append_pair("token_type_hint", "refresh_token")
            .append_pair("client_id", client_id);
        SecretString::new(ser.finish())
    };
    run_async(async {
        let client = build_client(HTTP_CONTROL_TIMEOUT)?;
        for attempt in 0..2 {
            if let Ok(resp) = client
                .post(&discovery.revocation_endpoint)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .body(encoded_form.as_str().to_owned())
                .send()
                .await
            {
                let status = resp.status().as_u16();
                if (200..300).contains(&status) {
                    return Ok(true);
                }
                if status < 500 {
                    return Ok(false);
                }
            }
            if attempt == 0 {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        Ok(false)
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::parse_iso_timestamp_ms;

    #[test]
    fn parse_iso_timestamp_ms_rejects_non_ascii_utf8_boundaries_without_panic() {
        assert_eq!(parse_iso_timestamp_ms("2026-12-14T12:00:你Z"), None);
        assert_eq!(parse_iso_timestamp_ms("2026-12-14T12:你:00Z"), None);
        assert_eq!(parse_iso_timestamp_ms("2026-12-14T你:00:00Z"), None);
        assert_eq!(parse_iso_timestamp_ms("2026-12-你T12:00:00Z"), None);
        assert_eq!(parse_iso_timestamp_ms("2026-你-14T12:00:00Z"), None);
        assert_eq!(parse_iso_timestamp_ms("你1-12-14T12:00:00Z"), None);
        assert!(parse_iso_timestamp_ms("2026-12-14T12:00:00Z").is_some());
        assert_eq!(
            parse_iso_timestamp_ms("2026-12-14T12:00:00.123Z"),
            parse_iso_timestamp_ms("2026-12-14T12:00:00Z")
        );
    }
}
