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
    pub seq: u64,
    pub login: VerifiedLogin,
    pub selected_account_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum RefreshOutcome {
    Ok(VerifiedLogin, u64),
    Aborted(SecretString, String),
    Terminal(String),
    Transient(String),
}

pub(crate) struct RefreshInflight {
    state: Mutex<(bool, Option<RefreshOutcome>)>,
    cv: Condvar,
    #[cfg(test)]
    waiters: std::sync::atomic::AtomicUsize,
}

impl RefreshInflight {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, None)),
            cv: Condvar::new(),
            #[cfg(test)]
            waiters: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn waiter_count(&self) -> usize {
        self.waiters.load(std::sync::atomic::Ordering::Acquire)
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
        #[cfg(test)]
        struct WaiterCountGuard<'a>(&'a std::sync::atomic::AtomicUsize);
        #[cfg(test)]
        impl Drop for WaiterCountGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
        #[cfg(test)]
        let _waiter_guard = if !guard.0 {
            self.waiters
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Some(WaiterCountGuard(&self.waiters))
        } else {
            None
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
    pub session_generation: u64,
}

impl Lease {
    pub(crate) fn check(&self, profile_dir: &Path) -> Result<(), String> {
        let still_valid = runtime::with_runtime(profile_dir, |rt| {
            rt.request_epoch == self.epoch
                && rt.version_of(&self.reg_id) >= self.generation
                && rt.session_version_of(&self.reg_id) == self.session_generation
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

fn shared_client_for_host(
    host: Option<&dyn SpokeHost>,
    url: &str,
) -> Result<reqwest::Client, String> {
    runtime::resolve_http_client(host, url).map_err(|_| MSG_UNREACHABLE.to_owned())
}

fn run_async_for_host<F, T>(host: Option<&dyn SpokeHost>, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    if let Some(handle) = host
        .and_then(SpokeHost::runtime_handle)
        .and_then(|rh| rh.downcast_ref::<tokio::runtime::Handle>().cloned())
    {
        if tokio::runtime::Handle::try_current().is_err() {
            return handle.block_on(fut);
        }
    }
    runtime::shared_http_runtime()?.block_on(fut)
}

#[cfg(test)]
fn shared_client() -> Result<&'static reqwest::Client, String> {
    runtime::shared_http_client().map_err(|_| MSG_UNREACHABLE.to_owned())
}

#[cfg(test)]
fn run_async<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    run_async_for_host(None, fut)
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
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
    endpoints: &Endpoints,
) -> Result<OidcDiscovery, String> {
    if let Some(cached) = runtime::with_runtime(profile_dir, |rt| rt.discovery.clone())? {
        return Ok(cached);
    }
    let issuer_url = Url::parse(&endpoints.issuer).map_err(|e| e.to_string())?;
    let discovery_url = format!("{}/.well-known/openid-configuration", endpoints.issuer.trim_end_matches('/'));
    let body = run_async_for_host(host, async {
        let client = shared_client_for_host(host, &discovery_url)?;
        let resp = client
            .get(&discovery_url)
            .timeout(HTTP_CONTROL_TIMEOUT)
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

pub(crate) fn ensure_discovery_on_start(
    host: Option<&dyn SpokeHost>,
    profile_dir: &Path,
) -> Result<(), String> {
    let Some(endpoints) = resolve_network_endpoints(profile_dir)? else {
        return Ok(());
    };
    ensure_discovery(host, profile_dir, &endpoints).map(|_| ())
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
    host: Option<&dyn SpokeHost>,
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
    let discovery = ensure_discovery(host, profile_dir, endpoints)?;
    let body = run_async_for_host(host, async {
        let client = shared_client_for_host(host, &discovery.jwks_uri)?;
        let resp = client
            .get(&discovery.jwks_uri)
            .timeout(HTTP_CONTROL_TIMEOUT)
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
    host: Option<&dyn SpokeHost>,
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
    let (keys, fetched_fresh) = fetch_jwks(host, profile_dir, endpoints, false, now_ms)?;
    let mut verified = keys
        .iter()
        .filter(|entry| jwk_matches(entry, alg, kid))
        .any(|entry| verify_jws_with_key(entry, alg, signing_input.as_bytes(), &sig_bytes));
    if !verified && !fetched_fresh {
        let (refreshed, _) = fetch_jwks(host, profile_dir, endpoints, true, now_ms)?;
        verified = refreshed
            .iter()
            .filter(|entry| jwk_matches(entry, alg, kid))
            .any(|entry| verify_jws_with_key(entry, alg, signing_input.as_bytes(), &sig_bytes));
    }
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
    host: Option<&dyn SpokeHost>,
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

    let (status, req_ids, bytes) = run_async_for_host(host, async {
        let client = shared_client_for_host(host, &endpoints.token_url)?;
        let resp = client
            .post(&endpoints.token_url)
            .timeout(HTTP_CONTROL_TIMEOUT)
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
                host,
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
            host,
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
    let refresh_token = data["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(match &grant {
            TokenGrant::RefreshToken { refresh_token } => Some(*refresh_token),
            TokenGrant::AuthorizationCode { .. } => None,
        })
        .unwrap_or("")
        .to_owned();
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

fn store_reg_is_usable_for_adoption(reg: &Value, now_ms: i64) -> bool {
    reg["connected"] == true
        && !reg["accessToken"].as_str().unwrap_or("").is_empty()
        && runtime::plan_enabled(reg)
        && expires_at_ms(reg.get("expiresAt")) > now_ms
}

fn verified_login_from_store_reg(reg: &Value) -> VerifiedLogin {
    let scopes = reg["scopes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    VerifiedLogin {
        client_id: reg["clientId"].as_str().unwrap_or("").to_owned(),
        subject: reg["subject"].as_str().unwrap_or("").to_owned(),
        issuer: reg["issuer"].as_str().unwrap_or("").to_owned(),
        email: reg["email"].as_str().unwrap_or("").to_owned(),
        access_token: SecretString::new(reg["accessToken"].as_str().unwrap_or("").to_owned()),
        refresh_token: SecretString::new(reg["refreshToken"].as_str().unwrap_or("").to_owned()),
        id_token: SecretString::new(reg["idToken"].as_str().unwrap_or("").to_owned()),
        scopes,
        expires_at: expires_at_ms(reg.get("expiresAt")),
        earliest_refresh_at: parse_earliest_refresh_ms(reg.get("earliestRefreshAt")),
    }
}

struct InflightLeaderGuard<'a> {
    profile_dir: &'a Path,
    reg_id: &'a str,
    inflight: Arc<RefreshInflight>,
    completed: bool,
}

impl<'a> InflightLeaderGuard<'a> {
    fn new(profile_dir: &'a Path, reg_id: &'a str, inflight: Arc<RefreshInflight>) -> Self {
        Self {
            profile_dir,
            reg_id,
            inflight,
            completed: false,
        }
    }

    fn cleanup_runtime(&self) {
        let _ = runtime::with_runtime(self.profile_dir, |rt| {
            if rt
                .refreshing
                .get(self.reg_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.inflight))
            {
                rt.refreshing.remove(self.reg_id);
            }
        });
    }

    fn complete(mut self, outcome: RefreshOutcome) {
        self.completed = true;
        self.cleanup_runtime();
        self.inflight.finish(outcome);
    }
}

impl Drop for InflightLeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.cleanup_runtime();
            self.inflight
                .finish(RefreshOutcome::Transient(MSG_UNREACHABLE.to_owned()));
        }
    }
}

fn clear_registration_tokens_in_store(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    reg_id: &str,
    expected_gen: u64,
    failed_rt: &str,
) -> Result<(), String> {
    let same_gen = runtime::with_runtime(profile_dir, |rt| rt.version_of(reg_id) == expected_gen)?;
    if !same_gen {
        return Ok(());
    }
    let mut data = runtime::read_chatgpt_store(host)?;
    let mut cleared = false;
    if let Some(regs) = data["registrations"].as_array_mut() {
        if let Some(reg) = regs.iter_mut().find(|r| r["id"].as_str() == Some(reg_id)) {
            let stored_rt =
                SecretString::new(reg["refreshToken"].as_str().unwrap_or("").to_owned());
            if !stored_rt.is_empty()
                && runtime::constant_time_eq(stored_rt.as_str().as_bytes(), failed_rt.as_bytes())
            {
                if let Some(obj) = reg.as_object_mut() {
                    obj.remove("accessToken");
                    obj.remove("refreshToken");
                    obj.remove("idToken");
                    obj.remove("expiresAt");
                    obj.remove("earliestRefreshAt");
                    obj.insert("scopes".into(), json!([]));
                    obj.insert("connected".into(), json!(false));
                    obj.insert("backgroundConsent".into(), json!(false));
                    cleared = true;
                }
            }
        }
    }
    if !cleared {
        return Ok(());
    }
    let still_same_gen =
        runtime::with_runtime(profile_dir, |rt| rt.version_of(reg_id) == expected_gen)?;
    if !still_same_gen {
        return Ok(());
    }
    runtime::write_chatgpt_store(host, &data)?;
    runtime::with_runtime(profile_dir, |rt| {
        rt.ended.insert(reg_id.to_owned());
        rt.bump_version(reg_id);
        rt.bump_session_version(reg_id);
        rt.request_epoch += 1;
        rt.model_catalogs.remove(reg_id);
    })?;
    Ok(())
}

enum CommitAbortReason {
    SigningOutOrEnded,
    StaleGeneration,
}

enum CommitOutcome {
    Committed(u64),
    Adopted(VerifiedLogin, u64),
    AbortedSigningOut,
    Aborted,
    Transient(String),
}

fn check_commit_runtime(
    profile_dir: &Path,
    reg_id: &str,
    expected_gen: u64,
) -> Result<Result<i64, CommitAbortReason>, String> {
    runtime::with_runtime(profile_dir, |rt| {
        if rt.ended.contains(reg_id) || rt.signing_out.contains(reg_id) {
            Err(CommitAbortReason::SigningOutOrEnded)
        } else if rt.version_of(reg_id) != expected_gen {
            Err(CommitAbortReason::StaleGeneration)
        } else {
            Ok(runtime::effective_now_ms(rt))
        }
    })
}

fn commit_refreshed_tokens_to_store(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    reg_id: &str,
    expected_gen: u64,
    expected_prev_rt: &str,
    login: &VerifiedLogin,
) -> CommitOutcome {
    let now_ms = match check_commit_runtime(profile_dir, reg_id, expected_gen) {
        Ok(Ok(now)) => now,
        Ok(Err(CommitAbortReason::SigningOutOrEnded)) => return CommitOutcome::AbortedSigningOut,
        Ok(Err(CommitAbortReason::StaleGeneration)) => return CommitOutcome::Aborted,
        Err(err) => return CommitOutcome::Transient(err),
    };

    let mut data = match runtime::read_chatgpt_store(host) {
        Ok(d) => d,
        Err(err) => return CommitOutcome::Transient(err),
    };

    let adopted = {
        let Some(regs) = data["registrations"].as_array_mut() else {
            return CommitOutcome::Aborted;
        };
        let Some(slot) = regs.iter_mut().find(|r| r["id"].as_str() == Some(reg_id)) else {
            return CommitOutcome::Aborted;
        };
        if slot["connected"] != true {
            return CommitOutcome::Aborted;
        }
        let current_rt = SecretString::new(slot["refreshToken"].as_str().unwrap_or("").to_owned());
        if !runtime::constant_time_eq(current_rt.as_str().as_bytes(), expected_prev_rt.as_bytes()) {
            if store_reg_is_usable_for_adoption(slot, now_ms) {
                Some(verified_login_from_store_reg(slot))
            } else {
                return CommitOutcome::Aborted;
            }
        } else {
            let bg = slot["backgroundConsent"] == true;
            let welcomed = slot["welcomed"] == true;
            *slot = registration_value(reg_id, login, bg, welcomed);
            None
        }
    };

    if let Some(adopted_login) = adopted {
        return match runtime::with_runtime(profile_dir, |rt| {
            if rt.ended.contains(reg_id) || rt.signing_out.contains(reg_id) {
                Err(CommitAbortReason::SigningOutOrEnded)
            } else {
                Ok(rt.version_of(reg_id))
            }
        }) {
            Ok(Ok(cur_gen)) => CommitOutcome::Adopted(adopted_login, cur_gen),
            Ok(Err(_)) => CommitOutcome::AbortedSigningOut,
            Err(err) => CommitOutcome::Transient(err),
        };
    }

    match check_commit_runtime(profile_dir, reg_id, expected_gen) {
        Ok(Ok(_)) => {}
        Ok(Err(CommitAbortReason::SigningOutOrEnded)) => return CommitOutcome::AbortedSigningOut,
        Ok(Err(CommitAbortReason::StaleGeneration)) => return CommitOutcome::Aborted,
        Err(err) => return CommitOutcome::Transient(err),
    }

    if let Err(err) = runtime::write_chatgpt_store(host, &data) {
        return CommitOutcome::Transient(err);
    }

    match runtime::with_runtime(profile_dir, |rt| rt.bump_version(reg_id)) {
        Ok(new_gen) => CommitOutcome::Committed(new_gen),
        Err(err) => CommitOutcome::Transient(err),
    }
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
) -> Result<(VerifiedLogin, u64), String> {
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
            Some(RefreshOutcome::Ok(login, gen)) => Ok((login, gen)),
            Some(
                RefreshOutcome::Aborted(_, message)
                | RefreshOutcome::Terminal(message)
                | RefreshOutcome::Transient(message),
            ) => Err(message),
            None => Err(MSG_UNREACHABLE.to_owned()),
        };
    }

    let guard = InflightLeaderGuard::new(profile_dir, reg_id, inflight);

    let data = match runtime::read_chatgpt_store(host) {
        Ok(d) => d,
        Err(err) => {
            guard.complete(RefreshOutcome::Transient(err.clone()));
            return Err(err);
        }
    };
    let (ended, signing_out, cur_gen, now_ms) = match runtime::with_runtime(profile_dir, |rt| {
        (
            rt.ended.contains(reg_id),
            rt.signing_out.contains(reg_id),
            rt.version_of(reg_id),
            runtime::effective_now_ms(rt),
        )
    }) {
        Ok(v) => v,
        Err(err) => {
            guard.complete(RefreshOutcome::Transient(err.clone()));
            return Err(err);
        }
    };
    let reg = data["registrations"]
        .as_array()
        .and_then(|regs| regs.iter().find(|r| r["id"].as_str() == Some(reg_id)));
    let Some(reg) = reg.filter(|r| !ended && !signing_out && r["connected"] == true) else {
        guard.complete(RefreshOutcome::Transient(MSG_ABORTED.to_owned()));
        return Err(MSG_ABORTED.to_owned());
    };

    let stored_rt = SecretString::new(reg["refreshToken"].as_str().unwrap_or("").to_owned());
    let mut effective_rt = SecretString::new(params.refresh_token.to_owned());
    let mut effective_gen = generation;
    let mut effective_client_id = params.client_id.to_owned();
    let mut effective_subject = params.subject.to_owned();
    let mut effective_email = params.email.to_owned();
    let mut effective_id_token = SecretString::new(params.id_token.to_owned());

    if cur_gen != generation
        || !runtime::constant_time_eq(
            stored_rt.as_str().as_bytes(),
            params.refresh_token.as_bytes(),
        )
    {
        if store_reg_is_usable_for_adoption(reg, now_ms) {
            let adopted = verified_login_from_store_reg(reg);
            guard.complete(RefreshOutcome::Ok(adopted.clone(), cur_gen));
            return Ok((adopted, cur_gen));
        }
        if stored_rt.is_empty() {
            let msg = "ChatGPT access expired. Retry later or sign in again.".to_owned();
            guard.complete(RefreshOutcome::Transient(msg.clone()));
            return Err(msg);
        }
        effective_rt = stored_rt;
        effective_gen = cur_gen;
        effective_client_id = reg["clientId"].as_str().unwrap_or("").to_owned();
        effective_subject = reg["subject"].as_str().unwrap_or("").to_owned();
        effective_email = reg["email"].as_str().unwrap_or("").to_owned();
        effective_id_token = SecretString::new(reg["idToken"].as_str().unwrap_or("").to_owned());
    }

    let result = exchange_tokens(
        Some(host),
        profile_dir,
        TokenGrant::RefreshToken {
            refresh_token: effective_rt.as_str(),
        },
        ExpectedTokenContext {
            client_id: &effective_client_id,
            subject: Some(&effective_subject),
            email: &effective_email,
            id_token: effective_id_token.as_str(),
            nonce: None,
        },
    );

    match result {
        Ok(login) => {
            match commit_refreshed_tokens_to_store(
                host,
                profile_dir,
                reg_id,
                effective_gen,
                effective_rt.as_str(),
                &login,
            ) {
                CommitOutcome::Committed(new_gen) => {
                    guard.complete(RefreshOutcome::Ok(login.clone(), new_gen));
                    Ok((login, new_gen))
                }
                CommitOutcome::Adopted(adopted, adopted_gen) => {
                    guard.complete(RefreshOutcome::Ok(adopted.clone(), adopted_gen));
                    Ok((adopted, adopted_gen))
                }
                CommitOutcome::AbortedSigningOut => {
                    guard.complete(RefreshOutcome::Aborted(
                        login.refresh_token,
                        MSG_ABORTED.to_owned(),
                    ));
                    Err(MSG_ABORTED.to_owned())
                }
                CommitOutcome::Aborted => {
                    guard.complete(RefreshOutcome::Transient(MSG_ABORTED.to_owned()));
                    Err(MSG_ABORTED.to_owned())
                }
                CommitOutcome::Transient(message) => {
                    guard.complete(RefreshOutcome::Transient(message.clone()));
                    Err(message)
                }
            }
        }
        Err(err) => {
            let code = err.code().unwrap_or("").to_owned();
            let message = err.message().to_owned();
            if TERMINAL_REFRESH_CODES.contains(&code.as_str()) {
                let _ = clear_registration_tokens_in_store(
                    host,
                    profile_dir,
                    reg_id,
                    effective_gen,
                    effective_rt.as_str(),
                );
                guard.complete(RefreshOutcome::Terminal(message.clone()));
                Err(message)
            } else {
                guard.complete(RefreshOutcome::Transient(message.clone()));
                Err(message)
            }
        }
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

    let (ended, signing_out, paused, epoch, generation, session_generation, now_ms) =
        runtime::with_runtime(profile_dir, |rt| {
            (
                rt.ended.contains(&active_id),
                rt.signing_out.contains(&active_id),
                rt.paused.contains(&active_id),
                rt.request_epoch,
                rt.version_of(&active_id),
                rt.session_version_of(&active_id),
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

    let (access_token, final_exp, has_plan, final_gen) = if !refresh_tok.is_empty()
        && exp_ms <= now_ms.saturating_add(REFRESH_WINDOW_MS)
        && now_ms >= earliest_refresh
    {
        let client_id = reg["clientId"].as_str().unwrap_or("");
        let subject = reg["subject"].as_str().unwrap_or("");
        let email = reg["email"].as_str().unwrap_or("");
        let id_tok = SecretString::new(reg["idToken"].as_str().unwrap_or("").to_owned());
        let (next, next_gen) = run_single_flight_refresh(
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
        (next.access_token, next.expires_at, plan, next_gen)
    } else {
        (
            SecretString::new(reg["accessToken"].as_str().unwrap_or("").to_owned()),
            exp_ms,
            runtime::plan_enabled(&reg),
            generation,
        )
    };

    let lease = Lease {
        reg_id: active_id,
        access_token,
        epoch,
        generation: final_gen,
        session_generation,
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
    host: Option<&dyn SpokeHost>,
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
    let (status, req_ids, bytes) = run_async_for_host(host, async {
        let client = shared_client_for_host(host, &url)?;
        let resp = client
            .get(&url)
            .timeout(HTTP_CONTROL_TIMEOUT)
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
    let rows = fetch_model_catalog(Some(host), profile_dir, &lease, true)?;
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
    let catalog = fetch_model_catalog(Some(host), profile_dir, &lease, false)?;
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

    run_async_for_host(Some(host_ref), async {
        let client = shared_client_for_host(Some(host_ref), &url)?;
        let mut resp = client
            .post(&url)
            .timeout(HTTP_SSE_REQUEST_TIMEOUT)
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

pub(crate) fn revoke_refresh_token(
    host: Option<&dyn SpokeHost>,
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
    let Ok(discovery) = ensure_discovery(host, profile_dir, &endpoints) else {
        return false;
    };
    let encoded_form = {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        ser.append_pair("token", refresh_token)
            .append_pair("token_type_hint", "refresh_token")
            .append_pair("client_id", client_id);
        SecretString::new(ser.finish())
    };
    run_async_for_host(host, async {
        let client = shared_client_for_host(host, &discovery.revocation_endpoint)?;
        for attempt in 0..2 {
            if let Ok(resp) = client
                .post(&discovery.revocation_endpoint)
                .timeout(HTTP_CONTROL_TIMEOUT)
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
    use super::*;
    use morrow_ipc_dispatcher::Window;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    type Gate = Arc<(Mutex<(bool, bool)>, Condvar)>;

    struct TempProfile(PathBuf);

    impl TempProfile {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "morrow-cg-{tag}-{}-{}",
                std::process::id(),
                runtime::next_seq()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempProfile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct EphemeralEcSigner {
        rng: ring::rand::SystemRandom,
        kp: EcdsaKeyPair,
        x_b64: String,
        y_b64: String,
    }

    impl EphemeralEcSigner {
        fn new() -> Self {
            let rng = ring::rand::SystemRandom::new();
            let pkcs8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
            let kp =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
                    .unwrap();
            let (x_b64, y_b64) = {
                let pub_bytes = kp.public_key().as_ref();
                (
                    URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]),
                    URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]),
                )
            };
            Self {
                rng,
                kp,
                x_b64,
                y_b64,
            }
        }

        fn jwks_json(&self) -> Value {
            json!({
                "keys": [{
                    "kty": "EC",
                    "crv": "P-256",
                    "use": "sig",
                    "alg": "ES256",
                    "kid": "ec-test-1",
                    "x": self.x_b64,
                    "y": self.y_b64
                }]
            })
        }

        fn sign_es256(&self, claims: &Value) -> String {
            let hdr = json!({ "typ": "JWT", "alg": "ES256", "kid": "ec-test-1" });
            let hdr_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&hdr).unwrap());
            let pay_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
            let signing_input = format!("{hdr_b64}.{pay_b64}");
            let sig = self.kp.sign(&self.rng, signing_input.as_bytes()).unwrap();
            let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
            format!("{signing_input}.{sig_b64}")
        }
    }

    #[derive(Clone, Copy)]
    enum RefreshTokenBehavior {
        Rotate,
        Omit,
        Empty,
    }

    #[derive(Clone)]
    struct AuthServerState {
        base_url: String,
        single_use_tokens: bool,
        consumed_refresh_tokens: HashSet<String>,
        refresh_count: usize,
        jwks_fetch_count: usize,
        refresh_token_behavior: RefreshTokenBehavior,
        signer: Arc<EphemeralEcSigner>,
        issued_access_tokens: Vec<String>,
        issued_refresh_tokens: Vec<String>,
        token_gate: Option<Gate>,
        forced_error: Option<(u16, String, String)>,
    }

    struct LocalAuthServer {
        base_url: String,
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        state: Arc<Mutex<AuthServerState>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LocalAuthServer {
        fn start(single_use_tokens: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let base_url = format!("http://127.0.0.1:{}", addr.port());
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);
            let state = Arc::new(Mutex::new(AuthServerState {
                base_url: base_url.clone(),
                single_use_tokens,
                consumed_refresh_tokens: HashSet::new(),
                refresh_count: 0,
                jwks_fetch_count: 0,
                refresh_token_behavior: RefreshTokenBehavior::Rotate,
                signer: Arc::new(EphemeralEcSigner::new()),
                issued_access_tokens: Vec::new(),
                issued_refresh_tokens: Vec::new(),
                token_gate: None,
                forced_error: None,
            }));
            let st_ref = Arc::clone(&state);

            let handle = thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else {
                        break;
                    };
                    let s = Arc::clone(&st_ref);
                    thread::spawn(move || serve_auth_conn(stream, s));
                }
            });

            Self {
                base_url,
                addr,
                stop,
                state,
                handle: Some(handle),
            }
        }

        fn endpoints(&self) -> TestEndpoints {
            TestEndpoints {
                issuer: self.base_url.clone(),
                authorize_url: format!("{}/api/accounts/authorize", self.base_url),
                token_url: format!("{}/api/accounts/oauth/token", self.base_url),
                resource: RESOURCE.to_owned(),
                api_base: format!("{}/v1", self.base_url),
            }
        }
    }

    impl Drop for LocalAuthServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn read_http_req(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        while header_end.is_none() {
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            header_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
        }
        let h_end = header_end?;
        let head = std::str::from_utf8(&buf[..h_end]).ok()?.to_owned();
        let mut lines = head.split("\r\n");
        let req_line = lines.next()?.to_owned();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = buf[h_end + 4..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);
        Some((req_line, body))
    }

    fn write_json(stream: &mut TcpStream, status: &str, payload: &Value) {
        let body = payload.to_string();
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }

    fn serve_auth_conn(mut stream: TcpStream, state: Arc<Mutex<AuthServerState>>) {
        let Some((req_line, body)) = read_http_req(&mut stream) else {
            return;
        };
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");

        if method == "GET" && target == "/.well-known/openid-configuration" {
            let base = state.lock().unwrap().base_url.clone();
            write_json(
                &mut stream,
                "200 OK",
                &json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{base}/api/accounts/authorize"),
                    "token_endpoint": format!("{base}/api/accounts/oauth/token"),
                    "jwks_uri": format!("{base}/.well-known/jwks.json"),
                    "revocation_endpoint": format!("{base}/oauth/revoke"),
                }),
            );
            return;
        }

        if method == "GET" && target == "/.well-known/jwks.json" {
            let jwks = {
                let mut st = state.lock().unwrap();
                st.jwks_fetch_count += 1;
                st.signer.jwks_json()
            };
            write_json(&mut stream, "200 OK", &jwks);
            return;
        }

        if method == "POST" && target == "/oauth/revoke" {
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            return;
        }

        if method == "POST" && target == "/api/accounts/oauth/token" {
            let params: HashMap<String, String> =
                url::form_urlencoded::parse(&body).into_owned().collect();
            let gate = {
                let mut st = state.lock().unwrap();
                st.refresh_count += 1;
                st.token_gate.clone()
            };
            if let Some(gate) = gate {
                let (lock, cv) = &*gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
            }

            let rt_in = params.get("refresh_token").cloned().unwrap_or_default();
            let client_id = params.get("client_id").cloned().unwrap_or_default();
            let (base, seq_num, reused, forced_error, signer, rt_behavior) = {
                let mut st = state.lock().unwrap();
                let reused =
                    st.single_use_tokens && !st.consumed_refresh_tokens.insert(rt_in.clone());
                (
                    st.base_url.clone(),
                    st.refresh_count,
                    reused,
                    st.forced_error.clone(),
                    Arc::clone(&st.signer),
                    st.refresh_token_behavior,
                )
            };

            if let Some((status, code, msg)) = forced_error {
                let status_line = if status >= 500 {
                    "503 Service Unavailable"
                } else {
                    "400 Bad Request"
                };
                write_json(
                    &mut stream,
                    status_line,
                    &json!({ "error": { "code": code, "message": msg } }),
                );
                return;
            }
            if reused {
                write_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "error": { "code": "refresh_token_reused", "message": "refresh token reused" } }),
                );
                return;
            }

            let now_s = runtime::now_ms() / 1000;
            let id_jwt = signer.sign_es256(&json!({
                "iss": base,
                "aud": client_id,
                "sub": "sub-1",
                "email": "syn@example.invalid",
                "iat": now_s,
                "exp": now_s + 3600,
            }));
            let access_jwt = signer.sign_es256(&json!({
                "iss": base,
                "aud": RESOURCE,
                "sub": "sub-1",
                "client_id": client_id,
                "scope": SCOPES,
                "jti": format!("at-{seq_num}"),
                "iat": now_s,
                "exp": now_s + 3600,
            }));
            let mut payload = json!({
                "token_type": "Bearer",
                "access_token": access_jwt,
                "id_token": id_jwt,
                "scope": SCOPES,
                "expires_in": 3600,
            });
            match rt_behavior {
                RefreshTokenBehavior::Rotate => {
                    let new_rt = format!("rt-rot-{seq_num}");
                    payload["refresh_token"] = json!(new_rt);
                    let mut st = state.lock().unwrap();
                    st.issued_access_tokens.push(access_jwt.clone());
                    st.issued_refresh_tokens.push(new_rt);
                }
                RefreshTokenBehavior::Omit => {
                    state.lock().unwrap().issued_access_tokens.push(access_jwt);
                }
                RefreshTokenBehavior::Empty => {
                    payload["refresh_token"] = json!("");
                    state.lock().unwrap().issued_access_tokens.push(access_jwt);
                }
            }
            write_json(&mut stream, "200 OK", &payload);
            return;
        }

        write_json(&mut stream, "404 Not Found", &json!({}));
    }

    struct ControllableHost {
        profile: PathBuf,
        secrets: Arc<Mutex<HashMap<String, String>>>,
        write_gate: Arc<Mutex<Option<Gate>>>,
        write_error: Arc<Mutex<Option<String>>>,
    }

    impl ControllableHost {
        fn new(profile: &Path, secrets: Arc<Mutex<HashMap<String, String>>>) -> Self {
            Self {
                profile: profile.to_path_buf(),
                secrets,
                write_gate: Arc::new(Mutex::new(None)),
                write_error: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl SpokeHost for ControllableHost {
        fn profile_dir(&self) -> Option<&Path> {
            Some(&self.profile)
        }
        fn window(&self) -> Window {
            Window::AiSetup
        }
        fn reader_seed(&self) -> Option<&Value> {
            None
        }
        fn emit_event(&mut self, _channel: &str, _payload: Value) {}
        fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.lock().unwrap().get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            let gate = self.write_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let (lock, cv) = &*gate;
                let mut g = lock.lock().unwrap();
                g.0 = true;
                cv.notify_all();
                while !g.1 {
                    g = cv.wait(g).unwrap();
                }
            }
            if let Some(ref err) = *self.write_error.lock().unwrap() {
                return Err(err.clone());
            }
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
        fn open_external_url(&mut self, _url: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn seed_store_with_expiring_reg(
        secrets: &Arc<Mutex<HashMap<String, String>>>,
        issuer: &str,
        access_token: &str,
        refresh_token: &str,
        expires_at_ms: i64,
    ) {
        let store = json!({
            "version": 1,
            "hostId": "urn:uuid:host-1",
            "activeId": "reg-1",
            "registrations": [{
                "id": "reg-1",
                "clientId": "cid-1",
                "subject": "sub-1",
                "issuer": issuer,
                "email": "syn@example.invalid",
                "accessToken": access_token,
                "refreshToken": refresh_token,
                "idToken": "id-init",
                "scopes": ["openid", "profile", "email", "offline_access", "resource.invoke", "chatgpt.tokens.use.direct"],
                "expiresAt": expires_at_ms,
                "earliestRefreshAt": 0,
                "connected": true,
                "backgroundConsent": false,
                "welcomed": true
            }]
        });
        secrets
            .lock()
            .unwrap()
            .insert(runtime::CHATGPT_SECRET.to_owned(), store.to_string());
    }

    fn wait_gate_entered(gate: &Gate) {
        let (lock, cv) = &**gate;
        let mut g = lock.lock().unwrap();
        while !g.0 {
            g = cv.wait(g).unwrap();
        }
    }

    fn release_gate(gate: &Gate) {
        let (lock, cv) = &**gate;
        lock.lock().unwrap().1 = true;
        cv.notify_all();
    }

    fn wait_for_inflight_waiter(profile_dir: &Path, reg_id: &str) {
        for _ in 0..2000 {
            let count = runtime::with_runtime(profile_dir, |rt| {
                rt.refreshing
                    .get(reg_id)
                    .map_or(0, |inf| inf.waiter_count())
            })
            .unwrap();
            if count >= 1 {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("timed out waiting for follower to join RefreshInflight");
    }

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

    #[test]
    fn r13_s6b_single_flight_refresh_holds_barrier_across_store_commit_and_bumps_version() {
        let profile = TempProfile::new("s6b-t1");
        let server = LocalAuthServer::start(true);
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let secrets = Arc::new(Mutex::new(HashMap::new()));
        seed_store_with_expiring_reg(
            &secrets,
            &server.base_url,
            "at-init",
            "rt-1",
            runtime::now_ms() + 10_000,
        );

        let write_gate: Gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let mut h1 = ControllableHost::new(&profile.0, Arc::clone(&secrets));
        *h1.write_gate.lock().unwrap() = Some(Arc::clone(&write_gate));
        let p1 = profile.0.clone();
        let t1 = thread::spawn(move || acquire_lease(&mut h1, &p1, false));

        wait_gate_entered(&write_gate);
        assert_eq!(server.state.lock().unwrap().refresh_count, 1);
        assert!(
            runtime::with_runtime(&profile.0, |rt| rt.refreshing.contains_key("reg-1")).unwrap(),
            "barrier must stay held until write_secret completes"
        );

        let mut h2 = ControllableHost::new(&profile.0, Arc::clone(&secrets));
        let p2 = profile.0.clone();
        let t2 = thread::spawn(move || acquire_lease(&mut h2, &p2, false));
        wait_for_inflight_waiter(&profile.0, "reg-1");

        release_gate(&write_gate);
        let l1 = t1.join().unwrap().unwrap();
        let l2 = t2.join().unwrap().unwrap();

        let (expected_at, expected_rt, refresh_count) = {
            let st = server.state.lock().unwrap();
            (
                st.issued_access_tokens[0].clone(),
                st.issued_refresh_tokens[0].clone(),
                st.refresh_count,
            )
        };
        assert_eq!(refresh_count, 1);
        assert_eq!(l1.access_token.as_str(), expected_at);
        assert_eq!(l2.access_token.as_str(), expected_at);
        l1.check(&profile.0).unwrap();
        l2.check(&profile.0).unwrap();

        let ver = runtime::with_runtime(&profile.0, |rt| rt.version_of("reg-1")).unwrap();
        assert_eq!(ver, 1);

        let stored: Value =
            serde_json::from_str(&secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(stored["registrations"][0]["accessToken"], expected_at);
        assert_eq!(stored["registrations"][0]["refreshToken"], expected_rt);
    }

    #[test]
    fn r13_s6b_stale_pre_read_lease_adopts_rotated_token_and_cas_blocks_reused_token_wipe() {
        let profile = TempProfile::new("s6b-t2");
        let server = LocalAuthServer::start(true);
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let secrets = Arc::new(Mutex::new(HashMap::new()));
        seed_store_with_expiring_reg(
            &secrets,
            &server.base_url,
            "at-init",
            "rt-1",
            runtime::now_ms() + 10_000,
        );
        let mut host = ControllableHost::new(&profile.0, Arc::clone(&secrets));

        let pre_lease = Lease {
            reg_id: "reg-1".to_owned(),
            access_token: SecretString::new("at-init".to_owned()),
            epoch: 0,
            generation: 0,
            session_generation: 0,
        };
        pre_lease.check(&profile.0).unwrap();

        // Thread A refreshes rt-1 -> (at-2, rt-2) and bumps version 0 -> 1 without touching session_version.
        let lease_a = acquire_lease(&mut host, &profile.0, false).unwrap();
        assert_eq!(server.state.lock().unwrap().refresh_count, 1);
        pre_lease.check(&profile.0).unwrap();
        lease_a.check(&profile.0).unwrap();

        // Thread B enters run_single_flight_refresh with stale pre-read (rt-1, gen=0): adopts at-2 with 0 HTTP calls.
        let (adopted_login, adopted_gen) = run_single_flight_refresh(
            &mut host,
            &profile.0,
            RefreshParams {
                reg_id: "reg-1",
                client_id: "cid-1",
                subject: "sub-1",
                email: "syn@example.invalid",
                refresh_token: "rt-1",
                id_token: "id-init",
                generation: 0,
            },
        )
        .unwrap();
        assert_eq!(server.state.lock().unwrap().refresh_count, 1);
        assert_eq!(adopted_gen, 1);
        assert_eq!(
            adopted_login.access_token.as_str(),
            lease_a.access_token.as_str()
        );
        let lease_b = Lease {
            reg_id: "reg-1".to_owned(),
            access_token: adopted_login.access_token,
            epoch: 0,
            generation: adopted_gen,
            session_generation: 0,
        };
        lease_b.check(&profile.0).unwrap();

        // Terminal clear for stale (gen=0, rt-1) must not wipe rotated credentials.
        clear_registration_tokens_in_store(&mut host, &profile.0, "reg-1", 0, "rt-1").unwrap();
        let stored_after_stale_gen: Value =
            serde_json::from_str(&secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(
            stored_after_stale_gen["registrations"][0]["connected"],
            true
        );
        assert!(runtime::with_runtime(&profile.0, |rt| !rt.ended.contains("reg-1")).unwrap());

        // Even when runtime version matches (gen=1), a 400 refresh_token_reused on rt-rot-1 must not wipe
        // a newer store token (at-3, rt-3) written while exchange_tokens was in flight.
        seed_store_with_expiring_reg(
            &secrets,
            &server.base_url,
            "at-2",
            "rt-rot-1",
            runtime::now_ms() + 10_000,
        );
        let token_gate: Gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        {
            let mut st = server.state.lock().unwrap();
            st.token_gate = Some(Arc::clone(&token_gate));
            st.forced_error = Some((
                400,
                "refresh_token_reused".to_owned(),
                "refresh token reused".to_owned(),
            ));
        }
        let mut host_race = ControllableHost::new(&profile.0, Arc::clone(&secrets));
        let p_race = profile.0.clone();
        let t_race = thread::spawn(move || acquire_lease(&mut host_race, &p_race, false));
        wait_gate_entered(&token_gate);

        seed_store_with_expiring_reg(
            &secrets,
            &server.base_url,
            "at-3",
            "rt-3",
            runtime::now_ms() + 3_600_000,
        );
        release_gate(&token_gate);
        assert!(t_race.join().unwrap().is_err());

        let stored_after_cas: Value =
            serde_json::from_str(&secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(stored_after_cas["registrations"][0]["connected"], true);
        assert_eq!(stored_after_cas["registrations"][0]["accessToken"], "at-3");
        assert_eq!(stored_after_cas["registrations"][0]["refreshToken"], "rt-3");
        assert!(runtime::with_runtime(&profile.0, |rt| !rt.ended.contains("reg-1")).unwrap());

        let lease_after_cas = acquire_lease(&mut host, &profile.0, false).unwrap();
        assert_eq!(lease_after_cas.access_token.as_str(), "at-3");

        // Sign-out immediately invalidates all previously held leases.
        let _ = runtime::chatgpt_sign_out(&mut host, &profile.0, &Value::Null).unwrap();
        assert!(pre_lease.check(&profile.0).is_err());
        assert!(lease_b.check(&profile.0).is_err());
        assert!(lease_after_cas.check(&profile.0).is_err());
    }

    #[test]
    fn r13_s6b_refresh_leader_guard_releases_inflight_on_store_write_error() {
        let profile = TempProfile::new("s6b-t3");
        let server = LocalAuthServer::start(false);
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let secrets = Arc::new(Mutex::new(HashMap::new()));
        seed_store_with_expiring_reg(
            &secrets,
            &server.base_url,
            "at-init",
            "rt-1",
            runtime::now_ms() + 10_000,
        );

        let token_gate: Gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        server.state.lock().unwrap().token_gate = Some(Arc::clone(&token_gate));

        let mut h1 = ControllableHost::new(&profile.0, Arc::clone(&secrets));
        *h1.write_error.lock().unwrap() = Some("keychain locked".to_owned());
        let p1 = profile.0.clone();
        let t1 = thread::spawn(move || acquire_lease(&mut h1, &p1, false));

        wait_gate_entered(&token_gate);
        let mut h2 = ControllableHost::new(&profile.0, Arc::clone(&secrets));
        let p2 = profile.0.clone();
        let t2 = thread::spawn(move || acquire_lease(&mut h2, &p2, false));
        wait_for_inflight_waiter(&profile.0, "reg-1");

        release_gate(&token_gate);
        let err1 = t1.join().unwrap().err().unwrap();
        let err2 = t2.join().unwrap().err().unwrap();
        assert!(err1.contains("keychain locked"));
        assert!(err2.contains("keychain locked"));
        assert!(runtime::with_runtime(&profile.0, |rt| rt.refreshing.is_empty()).unwrap());

        // Also verify Drop fallback when guard exits without complete().
        let inflight = Arc::new(RefreshInflight::new());
        runtime::with_runtime(&profile.0, |rt| {
            rt.refreshing
                .insert("reg-drop".to_owned(), Arc::clone(&inflight));
        })
        .unwrap();
        let guard = InflightLeaderGuard::new(&profile.0, "reg-drop", Arc::clone(&inflight));
        let waiter_inflight = Arc::clone(&inflight);
        let waiter = thread::spawn(move || waiter_inflight.wait());
        wait_for_inflight_waiter(&profile.0, "reg-drop");
        drop(guard);
        match waiter.join().unwrap() {
            Some(RefreshOutcome::Transient(msg)) => assert_eq!(msg, MSG_UNREACHABLE),
            other => panic!("unexpected drop outcome: {other:?}"),
        }
        assert!(runtime::with_runtime(&profile.0, |rt| rt.refreshing.is_empty()).unwrap());

        // Clearing write fault allows subsequent acquire_lease to refresh and commit cleanly.
        server.state.lock().unwrap().token_gate = None;
        let mut host_ok = ControllableHost::new(&profile.0, Arc::clone(&secrets));
        let lease_ok = acquire_lease(&mut host_ok, &profile.0, false).unwrap();
        lease_ok.check(&profile.0).unwrap();
        let stored: Value =
            serde_json::from_str(&secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(
            stored["registrations"][0]["accessToken"],
            lease_ok.access_token.as_str()
        );
    }

    #[test]
    fn refresh_token_preserved_when_omitted_or_empty_in_refresh_response() {
        let profile = TempProfile::new("rt-preserve");
        let server = LocalAuthServer::start(false);
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let secrets = Arc::new(Mutex::new(HashMap::new()));
        let mut host = ControllableHost::new(&profile.0, Arc::clone(&secrets));

        // Case 1: response omits refresh_token entirely (RFC 6749 section 6).
        server.state.lock().unwrap().refresh_token_behavior = RefreshTokenBehavior::Omit;
        seed_store_with_expiring_reg(
            &secrets,
            &server.base_url,
            "at-init",
            "rt-original",
            runtime::now_ms() + 10_000,
        );
        let lease1 = acquire_lease(&mut host, &profile.0, false).unwrap();
        lease1.check(&profile.0).unwrap();
        let stored1: Value =
            serde_json::from_str(&secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(
            stored1["registrations"][0]["refreshToken"], "rt-original",
            "omitted refresh_token must preserve existing refresh_token"
        );

        // Case 2: response returns empty string refresh_token.
        server.state.lock().unwrap().refresh_token_behavior = RefreshTokenBehavior::Empty;
        seed_store_with_expiring_reg(
            &secrets,
            &server.base_url,
            "at-second",
            "rt-original",
            runtime::now_ms() + 10_000,
        );
        let lease2 = acquire_lease(&mut host, &profile.0, false).unwrap();
        lease2.check(&profile.0).unwrap();
        let stored2: Value =
            serde_json::from_str(&secrets.lock().unwrap()[runtime::CHATGPT_SECRET]).unwrap();
        assert_eq!(
            stored2["registrations"][0]["refreshToken"], "rt-original",
            "empty refresh_token must preserve existing refresh_token"
        );
    }

    #[test]
    fn verify_jwt_force_refreshes_jwks_on_same_kid_key_rotation_within_ttl() {
        let profile = TempProfile::new("jwks-same-kid-rot");
        let server = LocalAuthServer::start(false);
        runtime::set_test_endpoints(&profile.0, Some(server.endpoints()));
        let endpoints = resolve_network_endpoints(&profile.0).unwrap().unwrap();
        let now_ms = runtime::now_ms();
        let now_s = now_ms / 1000;

        // First verification populates the JWKS cache with the initial key (kid = "ec-test-1").
        let old_signer = Arc::clone(&server.state.lock().unwrap().signer);
        let claims = json!({
            "iss": server.base_url,
            "aud": "cid-1",
            "sub": "sub-1",
            "email": "syn@example.invalid",
            "iat": now_s,
            "exp": now_s + 3600,
        });
        let jwt_old = old_signer.sign_es256(&claims);
        verify_jwt(None, &profile.0, &endpoints, &jwt_old, "cid-1", None, now_ms).unwrap();
        assert_eq!(server.state.lock().unwrap().jwks_fetch_count, 1);

        // Rotate the server's keypair while keeping the same kid ("ec-test-1"), still within JWKS_TTL_MS.
        let new_signer = Arc::new(EphemeralEcSigner::new());
        server.state.lock().unwrap().signer = Arc::clone(&new_signer);
        let jwt_new = new_signer.sign_es256(&claims);

        let verified = verify_jwt(
            None,
            &profile.0,
            &endpoints,
            &jwt_new,
            "cid-1",
            None,
            now_ms + 1_000,
        )
        .expect("verify_jwt should force-refresh JWKS when cached matching kid fails signature");
        assert_eq!(verified.sub, "sub-1");
        assert_eq!(server.state.lock().unwrap().jwks_fetch_count, 2);
    }

    #[test]
    fn shared_client_and_run_async_reuse_process_runtime_and_respect_per_request_timeout() {
        let c1 = shared_client().expect("shared client");
        let c2 = runtime::shared_http_client().expect("runtime shared client");
        assert!(
            std::ptr::eq(c1, c2),
            "chatgpt must share the process-wide OnceLock reqwest Client"
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/slow") {
                    thread::sleep(Duration::from_millis(350));
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                } else if first_line.contains("/redir") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/never\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                }
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        let redir_status = run_async(async {
            let client = shared_client()?;
            let resp = client
                .get(format!("{base}/redir"))
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .map_err(|_| MSG_UNREACHABLE.to_owned())?;
            Ok(resp.status().as_u16())
        })
        .unwrap();
        assert_eq!(redir_status, 302);

        let timeout_err = run_async(async {
            let client = shared_client()?;
            client
                .get(format!("{base}/slow"))
                .timeout(Duration::from_millis(120))
                .send()
                .await
                .map_err(|_| MSG_UNREACHABLE.to_owned())?;
            Ok(())
        })
        .expect_err("per-request timeout must trigger on slow response");
        assert_eq!(timeout_err, MSG_UNREACHABLE);

        let ok_status = run_async(async {
            let client = shared_client()?;
            let resp = client
                .get(format!("{base}/ok"))
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .map_err(|_| MSG_UNREACHABLE.to_owned())?;
            Ok(resp.status().as_u16())
        })
        .unwrap();
        assert_eq!(ok_status, 200);

        stop.store(true, Ordering::SeqCst);
        let _ = srv.join();
    }

    #[test]
    fn shared_client_and_run_async_for_host_use_spoke_host_pool_for_https_and_fallback_for_http() {
        use morrow_ipc_dispatcher::runtime_seam::{HttpClientHandle, HttpProfile, RuntimeHandle};
        use std::sync::atomic::AtomicUsize;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let expected_rt_id = rt.handle().id();
        let https_only_client = Arc::new(
            reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        );
        let http_handle_calls = Arc::new(AtomicUsize::new(0));

        struct MockChatGptHost {
            rt_handle: Arc<tokio::runtime::Handle>,
            https_client: Arc<reqwest::Client>,
            http_handle_calls: Arc<AtomicUsize>,
        }
        impl SpokeHost for MockChatGptHost {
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
                    return Some(HttpClientHandle::new(
                        profile,
                        Arc::clone(&self.https_client),
                    ));
                }
                None
            }
        }

        let host = MockChatGptHost {
            rt_handle: Arc::new(rt.handle().clone()),
            https_client: https_only_client,
            http_handle_calls: Arc::clone(&http_handle_calls),
        };

        assert!(shared_client_for_host(Some(&host), "https://chatgpt.com/backend-api/codex/responses").is_ok());
        assert_eq!(http_handle_calls.load(Ordering::SeqCst), 1);
        assert!(shared_client_for_host(Some(&host), "http://127.0.0.1:8080/responses").is_ok());
        assert_eq!(http_handle_calls.load(Ordering::SeqCst), 1);

        let observed_rt_id = run_async_for_host(Some(&host), async {
            Ok(tokio::runtime::Handle::current().id())
        })
        .unwrap();
        assert_eq!(observed_rt_id, expected_rt_id);
    }
}
