use crate::{chatgpt, config, consent, provider, Error};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use morrow_fs_guard::{
    create_private_dir_nofollow, ensure_clean_absolute_path, inspect_regular_dir,
    read_regular_file_bounded, write_file_atomic_nofollow,
};
use morrow_ipc_dispatcher::{runtime_seam::HttpProfile, spoke::SpokeHost};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;

pub(crate) const API_KEY_SECRET: &str = "ai:api_key";
pub(crate) const CHATGPT_SECRET: &str = "ai:chatgpt_credentials";
const LOGIN_TIMEOUT_MS: i64 = 10 * 60 * 1000;
const MAX_HTTP_BYTES: usize = 4 * 1024 * 1024;
const MAX_JSON_FILE_BYTES: usize = 1024 * 1024;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

const MAX_CANONICAL_CACHE_ENTRIES: usize = 256;

struct RuntimeStore {
    runtimes: HashMap<PathBuf, ProfileRuntime>,
    canonical_paths: HashMap<PathBuf, PathBuf>,
    #[cfg(test)]
    canonicalize_calls_by_dir: HashMap<PathBuf, usize>,
}

impl RuntimeStore {
    fn new() -> Self {
        Self {
            runtimes: HashMap::new(),
            canonical_paths: HashMap::new(),
            #[cfg(test)]
            canonicalize_calls_by_dir: HashMap::new(),
        }
    }
}

static SEQ: AtomicU64 = AtomicU64::new(1);
static RUNTIMES: OnceLock<Mutex<RuntimeStore>> = OnceLock::new();

pub(crate) fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug)]
pub(crate) struct PendingLogin {
    pub attempt_id: u64,
    pub state: String,
    pub nonce: String,
    pub verifier: chatgpt::SecretString,
    pub redirect_uri: String,
    pub selected_account_id: Option<String>,
    pub selected_client_id: Option<String>,
    pub selected_subject: Option<String>,
    pub selected_email: String,
    pub selected_id_token: chatgpt::SecretString,
    pub expires_at: i64,
    pub phase: String,
    pub cancel_flag: Arc<AtomicBool>,
    pub listener_stop: Arc<AtomicBool>,
}

pub(crate) struct ProfileRuntime {
    pub nonce: String,
    pub consent_epoch: u64,
    pub consent_blocked: bool,
    pub request_epoch: u64,
    pub pending_login: Option<PendingLogin>,
    pub staged_login: Option<chatgpt::StagedLogin>,
    pub retry_client_id: Option<String>,
    pub discovery: Option<chatgpt::OidcDiscovery>,
    pub jwks: Option<chatgpt::JwksCache>,
    pub versions: HashMap<String, u64>,
    pub session_versions: HashMap<String, u64>,
    pub refreshing: HashMap<String, Arc<chatgpt::RefreshInflight>>,
    pub signing_out: HashSet<String>,
    pub model_catalogs: HashMap<String, chatgpt::CachedModels>,
    pub last_phase: String,
    pub last_message: String,
    pub paused: HashSet<String>,
    pub ended: HashSet<String>,
    pub canonical_key_verified: bool,
    pub legacy_api_key_migrated: bool,
    #[cfg(test)]
    pub test_endpoints: Option<chatgpt::TestEndpoints>,
    #[cfg(test)]
    pub clock_offset_ms: i64,
}

impl ProfileRuntime {
    fn try_new(profile_dir: &Path) -> Result<Self, String> {
        Ok(Self {
            nonce: format!("rt-{}", new_uuid()?),
            consent_epoch: 0,
            consent_blocked: false,
            request_epoch: 0,
            pending_login: None,
            staged_login: None,
            retry_client_id: None,
            discovery: None,
            jwks: None,
            versions: HashMap::new(),
            session_versions: HashMap::new(),
            refreshing: HashMap::new(),
            signing_out: HashSet::new(),
            model_catalogs: HashMap::new(),
            last_phase: "idle".to_owned(),
            last_message: String::new(),
            paused: HashSet::new(),
            ended: HashSet::new(),
            canonical_key_verified: false,
            legacy_api_key_migrated: false,
            #[cfg(test)]
            test_endpoints: None,
            #[cfg(test)]
            clock_offset_ms: 0,
        }
        .with_seed(profile_dir))
    }

    fn with_seed(self, _profile_dir: &Path) -> Self {
        self
    }

    pub(crate) fn version_of(&self, id: &str) -> u64 {
        self.versions.get(id).copied().unwrap_or(0)
    }

    pub(crate) fn bump_version(&mut self, id: &str) -> u64 {
        let next = self.version_of(id).saturating_add(1);
        self.versions.insert(id.to_owned(), next);
        next
    }

    pub(crate) fn session_version_of(&self, id: &str) -> u64 {
        self.session_versions.get(id).copied().unwrap_or(0)
    }

    pub(crate) fn bump_session_version(&mut self, id: &str) -> u64 {
        let next = self.session_version_of(id).saturating_add(1);
        self.session_versions.insert(id.to_owned(), next);
        next
    }
}

pub(crate) fn effective_now_ms(rt: &ProfileRuntime) -> i64 {
    #[cfg(test)]
    {
        now_ms().saturating_add(rt.clock_offset_ms)
    }
    #[cfg(not(test))]
    {
        let _ = rt;
        now_ms()
    }
}

fn is_regular_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
}

fn resolve_runtime_key(store: &mut RuntimeStore, profile_dir: &Path) -> (PathBuf, bool) {
    let regular_dir = is_regular_non_symlink_dir(profile_dir);
    if regular_dir {
        if store
            .runtimes
            .get(profile_dir)
            .is_some_and(|rt| rt.canonical_key_verified)
        {
            return (profile_dir.to_path_buf(), true);
        }
        if let Some(canonical) = store.canonical_paths.get(profile_dir) {
            return (canonical.clone(), true);
        }
    } else {
        store.canonical_paths.remove(profile_dir);
    }

    #[cfg(test)]
    {
        *store
            .canonicalize_calls_by_dir
            .entry(profile_dir.to_path_buf())
            .or_insert(0) += 1;
    }

    match fs::canonicalize(profile_dir) {
        Ok(canonical) => {
            if regular_dir && canonical != profile_dir {
                if store.canonical_paths.len() >= MAX_CANONICAL_CACHE_ENTRIES {
                    store.canonical_paths.clear();
                }
                store
                    .canonical_paths
                    .insert(profile_dir.to_path_buf(), canonical.clone());
            }
            (canonical, true)
        }
        Err(_) => (profile_dir.to_path_buf(), false),
    }
}

pub(crate) fn with_runtime<R>(
    profile_dir: &Path,
    f: impl FnOnce(&mut ProfileRuntime) -> R,
) -> Result<R, String> {
    use std::collections::hash_map::Entry;
    let lock = RUNTIMES.get_or_init(|| Mutex::new(RuntimeStore::new()));
    let mut guard = lock
        .lock()
        .map_err(|_| "Agent policy runtime state poisoned".to_owned())?;
    let (key, canonical_verified) = resolve_runtime_key(&mut guard, profile_dir);
    let entry = match guard.runtimes.entry(key.clone()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(ProfileRuntime::try_new(&key)?),
    };
    if canonical_verified {
        entry.canonical_key_verified = true;
    }
    let cur_now = effective_now_ms(entry);
    if let Some(pending) = &entry.pending_login {
        if cur_now >= pending.expires_at {
            if let Some(expired) = entry.pending_login.take() {
                expired.cancel_flag.store(true, Ordering::Release);
                expired.listener_stop.store(true, Ordering::Release);
            }
            entry.last_phase = "cancelled".to_owned();
            entry.last_message =
                "ChatGPT sign-in timed out. Retry to open a fresh sign-in.".to_owned();
        }
    }
    Ok(f(entry))
}

pub(crate) fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis()),
    )
    .unwrap_or(0)
}

fn fill_csprng_bytes_with(
    out: &mut [u8],
    fill: impl FnOnce(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<(), String> {
    fill(out).map_err(|_| "System CSPRNG unavailable".to_owned())
}

fn fill_csprng_bytes(out: &mut [u8]) -> Result<(), String> {
    fill_csprng_bytes_with(out, getrandom::getrandom)
}

pub(crate) fn new_uuid() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    fill_csprng_bytes(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11],
        bytes[12], bytes[13], bytes[14], bytes[15],
    ))
}

pub(crate) fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    fill_csprng_bytes(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn ensure_safe_config_path_shape(path: &Path) -> Result<(&Path, &str), String> {
    ensure_clean_absolute_path(path).map_err(|e| e.message)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "Configuration path is missing a parent directory.".to_owned())?;
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "Configuration path is missing a filename.".to_owned())?;
    Ok((parent, filename))
}

pub(crate) fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let (parent, filename) = ensure_safe_config_path_shape(path)?;
    let mut missing = Vec::new();
    let mut cursor = parent.to_path_buf();
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(_) => {
                inspect_regular_dir(&cursor).map_err(|e| e.message)?;
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(up) = cursor.parent().map(Path::to_path_buf) else {
                    return Err("Configuration path is missing a parent root directory.".to_owned());
                };
                missing.push(cursor);
                cursor = up;
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    for part in missing.into_iter().rev() {
        create_private_dir_nofollow(&part).map_err(|e| e.message)?;
    }
    let (real_parent, _) = inspect_regular_dir(parent).map_err(|e| e.message)?;

    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_JSON_FILE_BYTES {
        return Err("Configuration record exceeds size limit.".to_owned());
    }
    write_file_atomic_nofollow(&real_parent, filename, &bytes).map_err(|e| e.message)?;
    Ok(())
}

pub(crate) fn read_json_or_empty(path: &Path) -> Value {
    let Ok((parent, _)) = ensure_safe_config_path_shape(path) else {
        return json!({});
    };
    if inspect_regular_dir(parent).is_err() {
        return json!({});
    }
    let Ok(raw) = read_regular_file_bounded(path, MAX_JSON_FILE_BYTES) else {
        return json!({});
    };
    serde_json::from_slice::<Value>(&raw)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn migrate_legacy_plaintext_api_key(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
) -> Result<bool, String> {
    let ai_path = profile_dir.join("ai.json");
    let (parent, _) = ensure_safe_config_path_shape(&ai_path)?;
    if is_regular_non_symlink_dir(profile_dir)
        && with_runtime(profile_dir, |rt| rt.legacy_api_key_migrated)?
    {
        return Ok(false);
    }
    match fs::symlink_metadata(&ai_path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.to_string()),
    }
    inspect_regular_dir(parent).map_err(|e| e.message)?;
    let raw = read_regular_file_bounded(&ai_path, MAX_JSON_FILE_BYTES).map_err(|e| e.message)?;
    let mut parsed: Value = serde_json::from_slice(&raw)
        .map_err(|_| "Could not parse legacy ai.json during credential migration.".to_owned())?;
    let Some(obj) = parsed.as_object_mut() else {
        with_runtime(profile_dir, |rt| {
            rt.legacy_api_key_migrated = true;
        })?;
        return Ok(false);
    };
    if !obj.contains_key("apiKey") {
        with_runtime(profile_dir, |rt| {
            rt.legacy_api_key_migrated = true;
        })?;
        return Ok(false);
    }
    let legacy_key = obj
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if !legacy_key.is_empty() {
        let existing = read_api_key_secret(host)?;
        if existing.is_empty() {
            host.write_secret(API_KEY_SECRET, &json!({ "apiKey": legacy_key }).to_string())?;
            let confirmed = read_api_key_secret(host)?;
            if confirmed != legacy_key {
                return Err(
                    "Failed to verify migrated API key in secure storage; legacy ai.json preserved."
                        .to_owned(),
                );
            }
        }
    }
    obj.remove("apiKey");
    write_json_atomic(&ai_path, &Value::Object(obj.clone()))?;
    with_runtime(profile_dir, |rt| {
        rt.legacy_api_key_migrated = true;
    })?;
    Ok(true)
}

fn trim_non_empty(value: &Value, key: &str) -> Option<String> {
    value[key]
        .as_str()
        .map(crate::js::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn read_legacy_ai_config_secret(host: &dyn SpokeHost) -> Result<Value, String> {
    let Some(raw) = host.read_secret("ai-config")? else {
        return Ok(json!({}));
    };
    Ok(serde_json::from_str::<Value>(&raw)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({})))
}

pub(crate) fn load_config_record(
    host: &dyn SpokeHost,
    profile_dir: &Path,
) -> Result<config::Config, String> {
    let env_base_url = std::env::var("MORROW_AI_BASE_URL").ok();
    let env_model = std::env::var("MORROW_AI_MODEL").ok();
    let env_api_key = std::env::var("MORROW_AI_API_KEY").ok();
    let env_xai_key = std::env::var("XAI_API_KEY").ok();
    load_config_record_with_env_vars(
        host,
        profile_dir,
        env_base_url.as_deref(),
        env_model.as_deref(),
        env_api_key.as_deref(),
        env_xai_key.as_deref(),
    )
}

#[cfg(test)]
pub(crate) fn load_config_record_with_env(
    host: &dyn SpokeHost,
    profile_dir: &Path,
    env_api_key: Option<&str>,
) -> Result<config::Config, String> {
    load_config_record_with_env_vars(host, profile_dir, None, None, env_api_key, None)
}

pub(crate) fn load_config_record_with_env_vars(
    host: &dyn SpokeHost,
    profile_dir: &Path,
    env_base_url: Option<&str>,
    env_model: Option<&str>,
    env_api_key: Option<&str>,
    env_xai_key: Option<&str>,
) -> Result<config::Config, String> {
    let file_cfg = read_json_or_empty(&profile_dir.join("ai.json"));
    let secret_cfg = read_legacy_ai_config_secret(host)?;

    let mut file = serde_json::Map::new();
    if let Some(url) =
        trim_non_empty(&file_cfg, "baseUrl").or_else(|| trim_non_empty(&secret_cfg, "baseUrl"))
    {
        file.insert("baseUrl".to_owned(), Value::String(url));
    }
    if let Some(model) =
        trim_non_empty(&file_cfg, "model").or_else(|| trim_non_empty(&secret_cfg, "model"))
    {
        file.insert("model".to_owned(), Value::String(model));
    }
    if let Some(auth_mode) =
        trim_non_empty(&file_cfg, "authMode").or_else(|| trim_non_empty(&secret_cfg, "authMode"))
    {
        file.insert("authMode".to_owned(), Value::String(auth_mode));
    }
    if let Some(cg_model) = trim_non_empty(&file_cfg, "chatgptModel")
        .or_else(|| trim_non_empty(&secret_cfg, "chatgptModel"))
    {
        file.insert("chatgptModel".to_owned(), Value::String(cg_model));
    }

    // Prefer SecretStore for the API key; only fall back to legacy ai.json, ai-config secret,
    // and then MORROW_AI_API_KEY / XAI_API_KEY when absent.
    let secret_key = read_api_key_secret(host)?;
    let saved_key = if !secret_key.is_empty() {
        Some(secret_key)
    } else {
        trim_non_empty(&file_cfg, "apiKey").or_else(|| trim_non_empty(&secret_cfg, "apiKey"))
    };
    if let Some(key) = saved_key {
        file.insert("apiKey".to_owned(), Value::String(key));
    }

    let mut env = serde_json::Map::new();
    if !file.contains_key("baseUrl") {
        if let Some(url) = env_base_url.map(crate::js::trim).filter(|s| !s.is_empty()) {
            env.insert(
                "MORROW_AI_BASE_URL".to_owned(),
                Value::String(url.to_owned()),
            );
        }
    }
    if !file.contains_key("model") {
        if let Some(model) = env_model.map(crate::js::trim).filter(|s| !s.is_empty()) {
            env.insert("MORROW_AI_MODEL".to_owned(), Value::String(model.to_owned()));
        }
    }
    if !file.contains_key("apiKey") {
        if let Some(key) = env_api_key.map(crate::js::trim).filter(|s| !s.is_empty()) {
            env.insert(
                "MORROW_AI_API_KEY".to_owned(),
                Value::String(key.to_owned()),
            );
        } else if let Some(key) = env_xai_key.map(crate::js::trim).filter(|s| !s.is_empty()) {
            env.insert("XAI_API_KEY".to_owned(), Value::String(key.to_owned()));
        }
    }

    Ok(config::load(&Value::Object(file), &Value::Object(env)))
}

pub(crate) fn public_config_json(cfg: &config::Config) -> Value {
    let pub_cfg = cfg.public();
    let key_hint = String::from_utf16_lossy(&pub_cfg.key_hint);
    json!({
        "baseUrl": pub_cfg.base_url,
        "model": pub_cfg.model,
        "hasKey": pub_cfg.has_key,
        "keyHint": key_hint,
        "authMode": pub_cfg.auth_mode,
        "chatgptModel": pub_cfg.chatgpt_model,
    })
}

fn read_api_key_secret(host: &dyn SpokeHost) -> Result<String, String> {
    let Some(raw) = host.read_secret(API_KEY_SECRET)? else {
        return Ok(String::new());
    };
    let trimmed = crate::js::trim(&raw);
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.starts_with('{') {
        let parsed: Value = serde_json::from_str(trimmed).unwrap_or(Value::Null);
        return Ok(parsed["apiKey"]
            .as_str()
            .map(crate::js::trim)
            .unwrap_or("")
            .to_owned());
    }
    Ok(trimmed.to_owned())
}

fn rollback_api_key_secret(host: &mut dyn SpokeHost, previous_secret: &str) {
    if previous_secret.is_empty() {
        let _ = host.delete_secret(API_KEY_SECRET);
    } else {
        let _ = host.write_secret(
            API_KEY_SECRET,
            &json!({ "apiKey": previous_secret }).to_string(),
        );
    }
}

pub(crate) fn save_config_record(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<Value, String> {
    let mut current_file = read_json_or_empty(&profile_dir.join("ai.json"));
    let current_secret = read_api_key_secret(host)?;
    if !current_secret.is_empty() {
        current_file["apiKey"] = Value::String(current_secret.clone());
    }
    let previous = config::load(&current_file, &json!({}));
    let account = chatgpt_status(host, profile_dir)?;

    let prepared = config::prepare_save(&current_file, input, &account).map_err(|e| e.message)?;
    let next_record = prepared.config.host_record();
    let next_key = next_record["apiKey"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();

    let prev_target = consent::target(previous.host_record(), &account, None);
    let next_target = consent::target(next_record, &account, None).map_err(|e| e.message)?;
    let should_revoke_consent =
        consent::configuration_changed(prev_target, Ok(next_target)).unwrap_or(true);

    // Persist or clear the keychain secret before touching ai.json so a keychain
    // failure never leaves a new baseUrl paired with a stale API key.
    let secret_changed = next_key != current_secret;
    if next_key.is_empty() {
        if !current_secret.is_empty() {
            host.delete_secret(API_KEY_SECRET)?;
        } else {
            let _ = host.delete_secret(API_KEY_SECRET);
        }
    } else {
        host.write_secret(API_KEY_SECRET, &json!({ "apiKey": next_key }).to_string())?;
    }

    // Revoke prior background consent before switching ai.json to the new destination.
    if should_revoke_consent {
        if let Err(err) = write_revoked_consent(profile_dir) {
            if secret_changed {
                rollback_api_key_secret(host, &current_secret);
            }
            return Err(err);
        }
    }

    // Never persist the plaintext API key back into ai.json.
    let disk_record = json!({
        "baseUrl": next_record["baseUrl"],
        "model": next_record["model"],
        "authMode": next_record["authMode"],
        "chatgptModel": next_record["chatgptModel"],
    });
    if let Err(err) = write_json_atomic(&profile_dir.join("ai.json"), &disk_record) {
        if secret_changed {
            rollback_api_key_secret(host, &current_secret);
        }
        return Err(err);
    }

    with_runtime(profile_dir, |rt| {
        rt.legacy_api_key_migrated = true;
        if prepared.invalidate_chatgpt_requests {
            rt.request_epoch += 1;
            if let Some(pending) = rt.pending_login.take() {
                pending.cancel_flag.store(true, Ordering::Release);
                pending.listener_stop.store(true, Ordering::Release);
            }
            rt.staged_login = None;
        }
    })?;

    let reloaded = load_config_record(host, profile_dir)?;
    Ok(public_config_json(&reloaded))
}

pub(crate) fn consent_snapshot(
    host: &dyn SpokeHost,
    profile_dir: &Path,
) -> Result<consent::Snapshot, Error> {
    let cfg = load_config_record(host, profile_dir).map_err(Error::new)?;
    let account = chatgpt_status(host, profile_dir).map_err(Error::new)?;
    let record = read_json_or_empty(&profile_dir.join("ai-consent.json"));
    let (nonce, epoch, blocked) = with_runtime(profile_dir, |rt| {
        (rt.nonce.clone(), rt.consent_epoch, rt.consent_blocked)
    })
    .map_err(Error::new)?;

    let selected = consent::target(cfg.host_record(), &account, None)?;
    let versions = consent::ScopeVersions::default();
    consent::Snapshot::capture(
        selected,
        consent::SavedConsent {
            record: &record,
            versions,
            blocked,
            nonce: &nonce,
            epoch,
        },
        |version| consent::target(cfg.host_record(), &account, Some(version)),
    )
}

pub(crate) fn consent_status(host: &dyn SpokeHost, profile_dir: &Path) -> Result<Value, String> {
    let snap = consent_snapshot(host, profile_dir).map_err(|e| e.message)?;
    let cfg = load_config_record(host, profile_dir)?;
    let account = chatgpt_status(host, profile_dir)?;
    let target = consent::target(cfg.host_record(), &account, None).map_err(|e| e.message)?;
    let dest = target.destination();
    let locality = if dest.local {
        "A local endpoint receives the reviewed source and may forward it according to its configuration."
    } else {
        "The selected destination receives the reviewed source directly."
    };
    Ok(json!({
        "destination": dest.destination,
        "model": dest.model,
        "label": dest.label,
        "ready": dest.ready,
        "blocker": dest.blocker,
        "local": dest.local,
        "token": snap.stamp(),
        "background": snap.background_allowed(),
        "locality": locality,
        "providerTerms": "Provider handling depends on its service and settings.",
    }))
}

pub(crate) fn grant_consent(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<Value, String> {
    let snap = consent_snapshot(host, profile_dir).map_err(|e| e.message)?;
    snap.check_grant(input).map_err(|e| e.message)?;

    let cfg = load_config_record(host, profile_dir)?;
    let account = chatgpt_status(host, profile_dir)?;
    let target = consent::target(cfg.host_record(), &account, None).map_err(|e| e.message)?;

    let consent_id = new_uuid()?;
    with_runtime(profile_dir, |rt| {
        rt.consent_epoch += 1;
        rt.consent_blocked = true;
    })?;

    if cfg.host_record()["authMode"] == "chatgpt" {
        let _ = chatgpt_preferences(host, profile_dir, &json!({ "backgroundConsent": true }));
    }

    let record = json!({
        "id": consent_id,
        "format": "ai-background-v1",
        "fingerprint": target.fingerprint(),
        "scopes": { "core": 1, "background": 1 },
        "background": true,
    });
    let write_res = write_json_atomic(&profile_dir.join("ai-consent.json"), &record);
    with_runtime(profile_dir, |rt| {
        rt.consent_blocked = false;
    })?;
    write_res?;
    consent_status(host, profile_dir)
}

fn write_revoked_consent(profile_dir: &Path) -> Result<(), String> {
    with_runtime(profile_dir, |rt| {
        rt.consent_epoch += 1;
    })?;
    let record = json!({
        "id": new_uuid()?,
        "format": "ai-background-v1",
        "background": false,
    });
    write_json_atomic(&profile_dir.join("ai-consent.json"), &record)
}

pub(crate) fn revoke_consent(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
) -> Result<Value, String> {
    write_revoked_consent(profile_dir)?;
    consent_status(host, profile_dir)
}

pub(crate) fn read_chatgpt_store(host: &dyn SpokeHost) -> Result<Value, String> {
    let Some(raw) = host.read_secret(CHATGPT_SECRET)? else {
        return Ok(json!({
            "version": 1,
            "hostId": "",
            "activeId": "",
            "registrations": [],
        }));
    };
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| {
        "ChatGPT credentials are locked or damaged. Unlock secure storage and retry; the saved file has been preserved.".to_owned()
    })?;
    if parsed["version"].as_i64() != Some(1)
        || !parsed["hostId"].is_string()
        || !parsed["registrations"].is_array()
    {
        return Err("ChatGPT credentials are locked or damaged. Unlock secure storage and retry; the saved file has been preserved.".to_owned());
    }
    Ok(parsed)
}

pub(crate) fn write_chatgpt_store(host: &mut dyn SpokeHost, store: &Value) -> Result<(), String> {
    let mut next = store.clone();
    next["version"] = json!(1);
    let encoded = chatgpt::SecretString::new(serde_json::to_string(&next).map_err(|e| e.to_string())?);
    host.write_secret(CHATGPT_SECRET, encoded.as_str())
}

pub(crate) fn plan_enabled(record: &Value) -> bool {
    let Some(scopes) = record["scopes"].as_array() else {
        return false;
    };
    scopes.iter().any(|s| s == "resource.invoke")
        && scopes.iter().any(|s| s == "chatgpt.tokens.use.direct")
}

pub(crate) fn chatgpt_status(host: &dyn SpokeHost, profile_dir: &Path) -> Result<Value, String> {
    let data = match read_chatgpt_store(host) {
        Ok(d) => d,
        Err(msg) => {
            return Ok(json!({
                "available": false,
                "message": msg,
                "phase": "locked",
                "accounts": [],
            }));
        }
    };
    let active_id = data["activeId"].as_str().unwrap_or("");
    let regs = data["registrations"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    with_runtime(profile_dir, |rt| {
        let active = regs
            .iter()
            .find(|r| !active_id.is_empty() && r["id"].as_str() == Some(active_id));
        let connected = active.is_some_and(|r| {
            r["connected"] == true
                && !r["id"]
                    .as_str()
                    .is_some_and(|id| rt.ended.contains(id) || rt.signing_out.contains(id))
        });
        let active_plan = active.is_some_and(plan_enabled);
        let accounts: Vec<Value> = regs
            .iter()
            .map(|r| {
                let id = r["id"].as_str().unwrap_or("");
                let tail: String = id
                    .chars()
                    .rev()
                    .take(6)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                let email = r["email"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("ChatGPT account");
                json!({
                    "id": id,
                    "label": format!("{email} · {tail}"),
                    "connected": r["connected"] == true
                        && !rt.ended.contains(id)
                        && !rt.signing_out.contains(id),
                    "planEnabled": plan_enabled(r),
                })
            })
            .collect();
        let phase = rt
            .pending_login
            .as_ref()
            .map_or_else(|| rt.last_phase.as_str(), |p| p.phase.as_str());
        let welcome = active.is_some_and(|r| {
            !r["accessToken"].as_str().unwrap_or("").is_empty()
                && plan_enabled(r)
                && r["welcomed"] != true
        });
        json!({
            "available": true,
            "phase": phase,
            "message": rt.last_message,
            "pending": rt.pending_login.is_some(),
            "activeId": active_id,
            "connectionRevision": rt.request_epoch,
            "connected": connected,
            "planEnabled": active_plan,
            "expiresAt": active.and_then(|r| r.get("expiresAt")).cloned().unwrap_or(Value::Null),
            "usagePaused": rt.paused.contains(active_id),
            "backgroundConsent": active.is_some_and(|r| r["backgroundConsent"] == true),
            "welcome": welcome,
            "accounts": accounts,
        })
    })
}

fn change_account_consent_guard(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    selected_id: Option<&str>,
) -> Result<(), String> {
    let cfg = load_config_record(host, profile_dir)?;
    if cfg.host_record()["authMode"] != "chatgpt" {
        return Ok(());
    }
    let current = chatgpt_status(host, profile_dir)?;
    let unchanged = selected_id
        .is_some_and(|id| current["activeId"].as_str() == Some(id) && current["connected"] == true);
    if !unchanged {
        revoke_consent(host, profile_dir)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_chatgpt_authorize_url(
    endpoints: &chatgpt::Endpoints,
    host_id: &str,
    redirect_uri: &str,
    selected: &Value,
    retry_client_id: Option<&str>,
    state: &str,
    nonce: &str,
    verifier: &str,
    enable_plan: bool,
) -> Result<String, String> {
    let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse(&endpoints.authorize_url).map_err(|e| e.to_string())?;
    {
        let mut qp = url.query_pairs_mut();
        let selected_client = selected["clientId"].as_str().filter(|s| !s.is_empty());
        let client_id = selected_client
            .or(retry_client_id)
            .unwrap_or("dynamic_agent_client");
        qp.append_pair("client_id", client_id)
            .append_pair("ext_agent_host_id", host_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", chatgpt::SCOPES)
            .append_pair("resource", &endpoints.resource)
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &code_challenge);
        if selected.is_null() && retry_client_id.is_none() {
            qp.append_pair("agent_name_hint", "Morrow Mail");
        } else if !selected.is_null() {
            if let Some(id_tok) = selected["idToken"].as_str().filter(|s| !s.is_empty()) {
                qp.append_pair("id_token_hint", id_tok);
            }
            if let Some(email) = selected["email"].as_str().filter(|s| !s.is_empty()) {
                qp.append_pair("login_hint", email);
            }
        }
        if enable_plan {
            qp.append_pair("prompt", "consent");
        }
    }
    Ok(url.into())
}

fn write_loopback_response(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nContent-Type: text/plain; charset=utf-8\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn parse_loopback_callback_target(stream: &mut TcpStream, expected_host: &str) -> Option<String> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > 16_384 {
                    return None;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return None,
        }
    }
    let text = std::str::from_utf8(&buf).ok()?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if method != "GET" || !version.starts_with("HTTP/1.") || !target.starts_with("/auth/callback?")
    {
        return None;
    }
    let host_ok = lines.take_while(|line| !line.is_empty()).any(|line| {
        line.split_once(':').is_some_and(|(name, val)| {
            name.trim().eq_ignore_ascii_case("host") && val.trim() == expected_host
        })
    });
    if host_ok && target.len() <= 16_000 {
        Some(target.to_owned())
    } else {
        None
    }
}

fn spawn_chatgpt_callback_listener(
    listener: TcpListener,
    profile_dir: PathBuf,
    expected_host: String,
    expires_at: i64,
    cancel_flag: Arc<AtomicBool>,
    listener_stop: Arc<AtomicBool>,
) -> Option<thread::JoinHandle<()>> {
    if listener.set_nonblocking(true).is_err() {
        return None;
    }
    Some(thread::spawn(move || {
        while !cancel_flag.load(Ordering::Acquire)
            && !listener_stop.load(Ordering::Acquire)
            && now_ms() < expires_at
        {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if let Some(target) =
                        parse_loopback_callback_target(&mut stream, &expected_host)
                    {
                        write_loopback_response(
                            &mut stream,
                            "200 OK",
                            "Return to Morrow Mail to check ChatGPT sign-in status. You can close this tab.",
                        );
                        let raw_url = format!("http://{expected_host}{target}");
                        let accepted = accept_chatgpt_callback_url(&profile_dir, &raw_url);
                        drop(stream);
                        if let Ok(Some(acc)) = accepted {
                            let _ = complete_chatgpt_callback_exchange(&profile_dir, acc);
                        }
                    } else {
                        write_loopback_response(&mut stream, "404 Not Found", "Not found");
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break,
            }
        }
    }))
}

fn fail_pending_login(profile_dir: &Path, message: &str) -> Result<(), String> {
    with_runtime(profile_dir, |rt| {
        if let Some(pending) = rt.pending_login.take() {
            pending.cancel_flag.store(true, Ordering::Release);
            pending.listener_stop.store(true, Ordering::Release);
        }
        rt.last_phase = "failed".to_owned();
        rt.last_message = message.to_owned();
    })
}

fn fail_pending_login_attempt(
    profile_dir: &Path,
    attempt_id: u64,
    message: &str,
) -> Result<(), String> {
    with_runtime(profile_dir, |rt| {
        if rt
            .pending_login
            .as_ref()
            .is_some_and(|p| p.attempt_id == attempt_id)
        {
            if let Some(pending) = rt.pending_login.take() {
                pending.cancel_flag.store(true, Ordering::Release);
                pending.listener_stop.store(true, Ordering::Release);
            }
            rt.last_phase = "failed".to_owned();
            rt.last_message = message.to_owned();
        }
    })
}

pub(crate) fn chatgpt_start(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<Value, String> {
    change_account_consent_guard(host, profile_dir, None)?;
    let _ = chatgpt_cancel(host, profile_dir);

    let mut data = read_chatgpt_store(host)?;
    let account_id = input["accountId"].as_str().filter(|s| !s.is_empty());
    let selected = if let Some(aid) = account_id {
        let is_signing_out = with_runtime(profile_dir, |rt| rt.signing_out.contains(aid))?;
        if is_signing_out {
            return Err("Wait for ChatGPT sign-out to finish, then retry.".to_owned());
        }
        data["registrations"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r["id"].as_str() == Some(aid)))
            .cloned()
            .ok_or_else(|| "Choose a saved ChatGPT account or add a new account.".to_owned())?
    } else {
        Value::Null
    };

    if data["hostId"].as_str().unwrap_or("").is_empty() {
        data["hostId"] = Value::String(format!("urn:uuid:{}", new_uuid()?));
        write_chatgpt_store(host, &data)?;
    }

    let start_err = || {
        "ChatGPT sign-in could not start. Check your browser, network and secure storage, then retry."
            .to_owned()
    };

    if chatgpt::ensure_discovery_on_start(Some(host), profile_dir).is_err() {
        let msg = start_err();
        fail_pending_login(profile_dir, &msg)?;
        return Err(msg);
    }

    let endpoints = chatgpt::authorize_endpoints(profile_dir)?;
    let retry_client_id = if account_id.is_none() {
        with_runtime(profile_dir, |rt| rt.retry_client_id.clone())?
    } else {
        None
    };

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| {
        let msg = start_err();
        let _ = fail_pending_login(profile_dir, &msg);
        msg
    })?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let redirect_uri = format!("http://127.0.0.1:{}/auth/callback", addr.port());
    let state = random_token()?;
    let nonce = random_token()?;
    let verifier = chatgpt::SecretString::new(random_token()?);
    let authorize_url = build_chatgpt_authorize_url(
        &endpoints,
        data["hostId"].as_str().unwrap_or(""),
        &redirect_uri,
        &selected,
        retry_client_id.as_deref(),
        &state,
        &nonce,
        verifier.as_str(),
        input["enablePlan"] == true,
    )?;

    if host.open_external_url(&authorize_url).is_err() {
        drop(listener);
        let msg = start_err();
        fail_pending_login(profile_dir, &msg)?;
        return Err(msg);
    }

    let expires_at = with_runtime(profile_dir, |rt| {
        effective_now_ms(rt).saturating_add(LOGIN_TIMEOUT_MS)
    })?;
    let attempt_id = SEQ.fetch_add(1, Ordering::Relaxed);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let listener_stop = Arc::new(AtomicBool::new(false));
    let selected_client_id = selected["clientId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(retry_client_id);
    with_runtime(profile_dir, |rt| {
        rt.pending_login = Some(PendingLogin {
            attempt_id,
            state,
            nonce,
            verifier,
            redirect_uri,
            selected_account_id: account_id.map(str::to_owned),
            selected_client_id,
            selected_subject: selected["subject"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            selected_email: selected["email"].as_str().unwrap_or("").to_owned(),
            selected_id_token: chatgpt::SecretString::new(
                selected["idToken"].as_str().unwrap_or("").to_owned(),
            ),
            expires_at,
            phase: "waiting".to_owned(),
            cancel_flag: Arc::clone(&cancel_flag),
            listener_stop: Arc::clone(&listener_stop),
        });
        rt.last_phase = "waiting".to_owned();
        rt.last_message =
            "Complete ChatGPT sign-in in your browser. Waiting for the callback…".to_owned();
    })?;
    let _ = spawn_chatgpt_callback_listener(
        listener,
        profile_dir.to_path_buf(),
        addr.to_string(),
        expires_at,
        cancel_flag,
        listener_stop,
    );
    chatgpt_status(host, profile_dir)
}

struct AcceptedCallback {
    attempt_id: u64,
    code: String,
    client_id: String,
    redirect_uri: String,
    nonce: String,
    verifier: chatgpt::SecretString,
    selected_account_id: Option<String>,
    selected_client_id_was_none: bool,
    selected_subject: Option<String>,
    selected_email: String,
    selected_id_token: chatgpt::SecretString,
    expires_at: i64,
    cancel_flag: Arc<AtomicBool>,
}

fn accept_chatgpt_callback_url(
    profile_dir: &Path,
    raw_url: &str,
) -> Result<Option<AcceptedCallback>, String> {
    if raw_url.len() > 16_000 {
        return Err(
            "Paste the complete callback URL from this sign-in's browser address bar.".to_owned(),
        );
    }
    let parsed = Url::parse(raw_url).map_err(|_| {
        "Paste the complete callback URL from this sign-in's browser address bar.".to_owned()
    })?;

    let mut params: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in parsed.query_pairs() {
        params
            .entry(k.into_owned())
            .or_default()
            .push(v.into_owned());
    }

    enum Precheck {
        Ready(Box<AcceptedCallback>),
        InvalidBeforeConsume(String),
        InvalidAfterConsume { attempt_id: u64, message: String },
    }

    let endpoints = chatgpt::authorize_endpoints(profile_dir)?;
    let outcome = with_runtime(profile_dir, |rt| {
        let cur_now = effective_now_ms(rt);
        let Some(attempt) = rt.pending_login.as_mut() else {
            return Precheck::InvalidBeforeConsume(
                "ChatGPT callback is stale or expired. Start a new sign-in.".to_owned(),
            );
        };
        if attempt.phase != "waiting" || cur_now >= attempt.expires_at {
            return Precheck::InvalidBeforeConsume(
                "ChatGPT callback is stale or expired. Start a new sign-in.".to_owned(),
            );
        }

        let Ok(base) = Url::parse(&attempt.redirect_uri) else {
            return Precheck::InvalidBeforeConsume(
                "The ChatGPT callback address does not match the pending sign-in.".to_owned(),
            );
        };
        if parsed.origin() != base.origin()
            || parsed.path() != base.path()
            || parsed.fragment().is_some()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Precheck::InvalidBeforeConsume(
                "The ChatGPT callback address does not match the pending sign-in.".to_owned(),
            );
        }

        for single in ["state", "code", "error", "client_id", "iss"] {
            if params.get(single).is_some_and(|v| v.len() > 1) {
                return Precheck::InvalidBeforeConsume(
                    "ChatGPT callback contains duplicate parameters.".to_owned(),
                );
            }
        }

        let got_state = params
            .get("state")
            .and_then(|v| v.first())
            .map(String::as_str)
            .unwrap_or("");
        if !constant_time_eq(got_state.as_bytes(), attempt.state.as_bytes()) {
            return Precheck::InvalidBeforeConsume(
                "ChatGPT callback state does not match. Start a new sign-in if this is an older callback."
                    .to_owned(),
            );
        }

        // Consume once (including provider errors) and stop the loopback listener.
        attempt.phase = "exchanging".to_owned();
        attempt.listener_stop.store(true, Ordering::Release);
        rt.last_phase = "exchanging".to_owned();

        if let Some(iss) = params.get("iss").and_then(|v| v.first()) {
            if iss != &endpoints.issuer {
                return Precheck::InvalidAfterConsume {
                    attempt_id: attempt.attempt_id,
                    message: "ChatGPT callback issuer did not match.".to_owned(),
                };
            }
        }

        if let Some(err_code) = params.get("error").and_then(|v| v.first()) {
            let message = if err_code == "access_denied" {
                "ChatGPT sign-in or plan permission was declined. Retry when ready."
            } else {
                "ChatGPT sign-in failed. Start a new sign-in."
            }
            .to_owned();
            return Precheck::InvalidAfterConsume {
                attempt_id: attempt.attempt_id,
                message,
            };
        }

        let code = params
            .get("code")
            .and_then(|v| v.first())
            .map(String::as_str)
            .unwrap_or("");
        let client_id = params
            .get("client_id")
            .and_then(|v| v.first())
            .map(String::as_str)
            .or(attempt.selected_client_id.as_deref())
            .unwrap_or("");
        let valid_client_id = client_id.strip_prefix("oaiapp_").is_some_and(|rest| {
            (1..=200).contains(&rest.len())
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        });
        if code.is_empty()
            || !valid_client_id
            || attempt
                .selected_client_id
                .as_deref()
                .is_some_and(|sel| sel != client_id)
        {
            return Precheck::InvalidAfterConsume {
                attempt_id: attempt.attempt_id,
                message:
                    "ChatGPT registration is incomplete or returned a different client ID. Retry sign-in."
                        .to_owned(),
            };
        }

        Precheck::Ready(Box::new(AcceptedCallback {
            attempt_id: attempt.attempt_id,
            code: code.to_owned(),
            client_id: client_id.to_owned(),
            redirect_uri: attempt.redirect_uri.clone(),
            nonce: attempt.nonce.clone(),
            verifier: attempt.verifier.clone(),
            selected_account_id: attempt.selected_account_id.clone(),
            selected_client_id_was_none: attempt.selected_client_id.is_none(),
            selected_subject: attempt.selected_subject.clone(),
            selected_email: attempt.selected_email.clone(),
            selected_id_token: attempt.selected_id_token.clone(),
            expires_at: attempt.expires_at,
            cancel_flag: Arc::clone(&attempt.cancel_flag),
        }))
    })?;

    match outcome {
        Precheck::InvalidBeforeConsume(msg) => Err(msg),
        Precheck::InvalidAfterConsume {
            attempt_id,
            message,
        } => {
            fail_pending_login_attempt(profile_dir, attempt_id, &message)?;
            Err(message)
        }
        Precheck::Ready(accepted) => Ok(Some(*accepted)),
    }
}

fn complete_chatgpt_callback_exchange(
    profile_dir: &Path,
    accepted: AcceptedCallback,
) -> Result<(), String> {
    let exchange_res = chatgpt::exchange_tokens(
        None,
        profile_dir,
        chatgpt::TokenGrant::AuthorizationCode {
            code: &accepted.code,
            code_verifier: accepted.verifier.as_str(),
            redirect_uri: &accepted.redirect_uri,
        },
        chatgpt::ExpectedTokenContext {
            client_id: &accepted.client_id,
            subject: accepted.selected_subject.as_deref(),
            email: &accepted.selected_email,
            id_token: accepted.selected_id_token.as_str(),
            nonce: Some(&accepted.nonce),
        },
    );

    with_runtime(profile_dir, |rt| {
        let cur_now = effective_now_ms(rt);
        let still_current = rt
            .pending_login
            .as_ref()
            .is_some_and(|p| p.attempt_id == accepted.attempt_id)
            && !accepted.cancel_flag.load(Ordering::Acquire)
            && cur_now < accepted.expires_at;
        if !still_current {
            return Err(
                "ChatGPT request cancelled because the connection or AI mode changed.".to_owned(),
            );
        }

        match exchange_res {
            Ok(login) => {
                rt.pending_login = None;
                rt.retry_client_id = None;
                rt.staged_login = Some(chatgpt::StagedLogin {
                    seq: next_seq(),
                    login,
                    selected_account_id: accepted.selected_account_id,
                });
                Ok(())
            }
            Err(err) => {
                if err.code() == Some("invalid_grant")
                    && accepted.selected_account_id.is_none()
                    && accepted.selected_client_id_was_none
                {
                    rt.retry_client_id = Some(accepted.client_id);
                }
                rt.pending_login = None;
                let msg = err.message().to_owned();
                rt.last_phase = "failed".to_owned();
                rt.last_message = msg.clone();
                Err(msg)
            }
        }
    })?
}

enum FlushStagedOutcome {
    Committed { reg_id: String, reg_val: Value },
    CancelledOrSuperseded,
    PermanentIdentityMismatch(String),
    TransientIo(String),
}

fn prepare_and_write_staged_login(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    staged: &chatgpt::StagedLogin,
) -> FlushStagedOutcome {
    let mut data = match read_chatgpt_store(host) {
        Ok(d) => d,
        Err(err) => return FlushStagedOutcome::TransientIo(err),
    };
    let regs = data["registrations"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if let Some(ref aid) = staged.selected_account_id {
        let by_acct = regs.iter().find(|r| r["id"].as_str() == Some(aid));
        if let Some(existing) = by_acct {
            if existing["subject"]
                .as_str()
                .filter(|s| !s.is_empty())
                .is_some_and(|sub| sub != staged.login.subject)
            {
                return FlushStagedOutcome::PermanentIdentityMismatch(
                    "ChatGPT returned a different account. The original connection was preserved."
                        .to_owned(),
                );
            }
        }
    }

    let by_client = regs
        .iter()
        .find(|r| r["clientId"].as_str() == Some(staged.login.client_id.as_str()));
    if let Some(existing) = by_client {
        if existing["subject"]
            .as_str()
            .filter(|s| !s.is_empty())
            .is_some_and(|sub| sub != staged.login.subject)
        {
            return FlushStagedOutcome::PermanentIdentityMismatch(
                "ChatGPT identity does not match the saved registration.".to_owned(),
            );
        }
    }

    let matched = staged
        .selected_account_id
        .as_deref()
        .and_then(|aid| regs.iter().find(|r| r["id"].as_str() == Some(aid)))
        .or(by_client);

    let reg_id = match matched
        .and_then(|r| r["id"].as_str())
        .filter(|s| !s.is_empty())
    {
        Some(s) => s.to_owned(),
        None => match new_uuid() {
            Ok(id) => id,
            Err(err) => return FlushStagedOutcome::TransientIo(err),
        },
    };
    let background_consent = matched.is_some_and(|r| r["backgroundConsent"] == true);
    let welcomed = matched.is_some_and(|r| r["welcomed"] == true);
    let reg_val = chatgpt::registration_value(&reg_id, &staged.login, background_consent, welcomed);

    let mut next_regs: Vec<Value> = regs
        .iter()
        .filter(|r| r["id"].as_str() != Some(reg_id.as_str()))
        .cloned()
        .collect();
    next_regs.push(reg_val.clone());
    data["registrations"] = Value::Array(next_regs);
    data["activeId"] = Value::String(reg_id.clone());

    let still_same_seq = match with_runtime(profile_dir, |rt| {
        rt.staged_login
            .as_ref()
            .is_some_and(|s| s.seq == staged.seq)
    }) {
        Ok(same) => same,
        Err(err) => return FlushStagedOutcome::TransientIo(err),
    };
    if !still_same_seq {
        return FlushStagedOutcome::CancelledOrSuperseded;
    }

    if let Err(err) = write_chatgpt_store(host, &data) {
        return FlushStagedOutcome::TransientIo(err);
    }

    FlushStagedOutcome::Committed { reg_id, reg_val }
}

fn flush_staged_login_inner(host: &mut dyn SpokeHost, profile_dir: &Path) -> Result<(), String> {
    let Some(staged) = with_runtime(profile_dir, |rt| rt.staged_login.clone())? else {
        return Ok(());
    };

    match prepare_and_write_staged_login(host, profile_dir, &staged) {
        FlushStagedOutcome::Committed { reg_id, reg_val } => {
            with_runtime(profile_dir, |rt| {
                if rt
                    .staged_login
                    .as_ref()
                    .is_some_and(|s| s.seq == staged.seq)
                {
                    rt.staged_login = None;
                }
                rt.bump_version(&reg_id);
                rt.bump_session_version(&reg_id);
                rt.paused.remove(&reg_id);
                rt.ended.remove(&reg_id);
                rt.model_catalogs.remove(&reg_id);
                rt.retry_client_id = None;
                rt.request_epoch += 1;
                rt.last_phase = "connected".to_owned();
                rt.last_message = if plan_enabled(&reg_val) {
                    "Connected to ChatGPT. Eligible AI requests use your ChatGPT plan."
                } else {
                    "Signed in. ChatGPT plan usage is disabled; enable it by signing in again."
                }
                .to_owned();
            })?;
            Ok(())
        }
        FlushStagedOutcome::CancelledOrSuperseded => Ok(()),
        FlushStagedOutcome::PermanentIdentityMismatch(msg) => {
            let _ = with_runtime(profile_dir, |rt| {
                if rt
                    .staged_login
                    .as_ref()
                    .is_some_and(|s| s.seq == staged.seq)
                {
                    rt.staged_login = None;
                    rt.last_phase = "failed".to_owned();
                    rt.last_message = msg.clone();
                }
            });
            Err(msg)
        }
        FlushStagedOutcome::TransientIo(msg) => {
            // Preserve staged_login for subsequent retries while keeping cancellation authoritative.
            let _ = with_runtime(profile_dir, |rt| {
                if rt
                    .staged_login
                    .as_ref()
                    .is_some_and(|s| s.seq == staged.seq)
                {
                    rt.last_phase = "failed".to_owned();
                    rt.last_message = msg.clone();
                }
            });
            Err(msg)
        }
    }
}

pub(crate) fn flush_staged_login_best_effort(host: &mut dyn SpokeHost, profile_dir: &Path) {
    let _ = flush_staged_login_inner(host, profile_dir);
}

pub(crate) fn chatgpt_callback(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<Value, String> {
    change_account_consent_guard(host, profile_dir, None)?;
    let raw_url = input.as_str().ok_or_else(|| {
        "Paste the complete callback URL from this sign-in's browser address bar.".to_owned()
    })?;
    if let Some(accepted) = accept_chatgpt_callback_url(profile_dir, raw_url)? {
        complete_chatgpt_callback_exchange(profile_dir, accepted)?;
    }
    flush_staged_login_inner(host, profile_dir)?;
    chatgpt_status(host, profile_dir)
}

pub(crate) fn chatgpt_cancel(host: &dyn SpokeHost, profile_dir: &Path) -> Result<Value, String> {
    with_runtime(profile_dir, |rt| {
        if let Some(pending) = rt.pending_login.take() {
            pending.cancel_flag.store(true, Ordering::Release);
            pending.listener_stop.store(true, Ordering::Release);
            rt.last_phase = "cancelled".to_owned();
            rt.last_message = "ChatGPT sign-in cancelled.".to_owned();
        }
        rt.staged_login = None;
    })?;
    chatgpt_status(host, profile_dir)
}

pub(crate) fn chatgpt_sign_out(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<Value, String> {
    let data = read_chatgpt_store(host)?;
    let target_id = input
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| data["activeId"].as_str().filter(|s| !s.is_empty()))
        .map(str::to_owned);

    change_account_consent_guard(host, profile_dir, None)?;
    let Some(id) = target_id else {
        return chatgpt_status(host, profile_dir);
    };

    let matched = data["registrations"]
        .as_array()
        .and_then(|regs| regs.iter().find(|r| r["id"].as_str() == Some(&id)));
    let Some(reg_snapshot) = matched else {
        return chatgpt_status(host, profile_dir);
    };
    let client_id = reg_snapshot["clientId"].as_str().unwrap_or("").to_owned();
    let stored_refresh =
        chatgpt::SecretString::new(reg_snapshot["refreshToken"].as_str().unwrap_or("").to_owned());

    let inflight = with_runtime(profile_dir, |rt| {
        rt.signing_out.insert(id.clone());
        rt.ended.insert(id.clone());
        rt.bump_version(&id);
        rt.bump_session_version(&id);
        rt.request_epoch += 1;
        if let Some(pending) = rt.pending_login.take() {
            pending.cancel_flag.store(true, Ordering::Release);
            pending.listener_stop.store(true, Ordering::Release);
        }
        rt.staged_login = None;
        rt.model_catalogs.remove(&id);
        rt.refreshing.get(&id).cloned()
    })?;

    let sign_out_work = (|| -> Result<bool, String> {
        let mut latest_refresh = stored_refresh.clone();
        let mut uncertain_refresh = false;
        let had_inflight = inflight.is_some();
        if let Some(outcome) = inflight.and_then(|inf| inf.wait()) {
            match outcome {
                chatgpt::RefreshOutcome::Ok(login, _) => {
                    latest_refresh = login.refresh_token;
                }
                chatgpt::RefreshOutcome::Aborted(refresh_token, _) => {
                    latest_refresh = refresh_token;
                }
                chatgpt::RefreshOutcome::Terminal(_)
                | chatgpt::RefreshOutcome::Transient(_) => {
                    uncertain_refresh = true;
                }
            }
        }

        let mut next_data = read_chatgpt_store(host)?;
        if let Some(regs) = next_data["registrations"].as_array_mut() {
            if let Some(reg) = regs.iter_mut().find(|r| r["id"].as_str() == Some(&id)) {
                if !had_inflight {
                    if let Some(fresh_rt) = reg["refreshToken"].as_str().filter(|s| !s.is_empty())
                    {
                        latest_refresh = chatgpt::SecretString::new(fresh_rt.to_owned());
                    }
                }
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
        write_chatgpt_store(host, &next_data)?;

        let revoked = if latest_refresh.is_empty() {
            !uncertain_refresh
        } else if uncertain_refresh {
            let _ = chatgpt::revoke_refresh_token(
                Some(host),
                profile_dir,
                &client_id,
                latest_refresh.as_str(),
            );
            false
        } else {
            chatgpt::revoke_refresh_token(
                Some(host),
                profile_dir,
                &client_id,
                latest_refresh.as_str(),
            )
        };
        Ok(revoked)
    })();

    let _ = with_runtime(profile_dir, |rt| {
        rt.signing_out.remove(&id);
    });
    let revocation_confirmed = sign_out_work?;

    with_runtime(profile_dir, |rt| {
        rt.last_phase = "signed_out".to_owned();
        rt.last_message = if revocation_confirmed {
            "Signed out of ChatGPT."
        } else {
            "Signed out locally. Remote revocation was not confirmed; disconnect Morrow Mail in ChatGPT settings."
        }
        .to_owned();
    })?;

    let mut st = chatgpt_status(host, profile_dir)?;
    st["revocationConfirmed"] = json!(revocation_confirmed);
    Ok(st)
}

pub(crate) fn chatgpt_select(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<Value, String> {
    let id = input
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Sign in to that ChatGPT account before selecting it.".to_owned())?;
    change_account_consent_guard(host, profile_dir, Some(id))?;
    let mut data = read_chatgpt_store(host)?;
    let blocked_in_rt =
        with_runtime(profile_dir, |rt| rt.ended.contains(id) || rt.signing_out.contains(id))?;
    let valid = data["registrations"].as_array().is_some_and(|regs| {
        regs.iter()
            .any(|r| r["id"].as_str() == Some(id) && r["connected"] == true)
    });
    if !valid || blocked_in_rt {
        return Err("Sign in to that ChatGPT account before selecting it.".to_owned());
    }
    if data["activeId"].as_str() != Some(id) {
        data["activeId"] = Value::String(id.to_owned());
        write_chatgpt_store(host, &data)?;
        with_runtime(profile_dir, |rt| {
            rt.request_epoch += 1;
            if let Some(pending) = rt.pending_login.take() {
                pending.cancel_flag.store(true, Ordering::Release);
                pending.listener_stop.store(true, Ordering::Release);
            }
            rt.staged_login = None;
        })?;
    }
    chatgpt_status(host, profile_dir)
}

pub(crate) fn chatgpt_preferences(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<Value, String> {
    let mut data = read_chatgpt_store(host)?;
    let active_id = data["activeId"].as_str().unwrap_or("").to_owned();
    let is_ended = with_runtime(profile_dir, |rt| {
        rt.ended.contains(&active_id) || rt.signing_out.contains(&active_id)
    })?;
    let bg_consent = input["backgroundConsent"].as_bool();
    let welcome_seen = input["welcomeSeen"].as_bool() == Some(true);

    let mut found = false;
    if let Some(regs) = data["registrations"].as_array_mut() {
        if let Some(reg) = regs
            .iter_mut()
            .find(|r| !active_id.is_empty() && r["id"].as_str() == Some(&active_id))
        {
            if reg["connected"] == true && !is_ended {
                found = true;
                if let Some(bg) = bg_consent {
                    reg["backgroundConsent"] = json!(bg);
                }
                if welcome_seen {
                    reg["welcomed"] = json!(true);
                }
            }
        }
    }
    if !found {
        return Err("Connect ChatGPT first.".to_owned());
    }
    write_chatgpt_store(host, &data)?;
    if bg_consent == Some(false) {
        with_runtime(profile_dir, |rt| {
            rt.request_epoch += 1;
        })?;
    }
    chatgpt_status(host, profile_dir)
}

pub(crate) fn chatgpt_resume_usage(
    host: &dyn SpokeHost,
    profile_dir: &Path,
) -> Result<Value, String> {
    let data = read_chatgpt_store(host)?;
    let active_id = data["activeId"].as_str().unwrap_or("").to_owned();
    with_runtime(profile_dir, |rt| {
        rt.paused.remove(&active_id);
    })?;
    chatgpt_status(host, profile_dir)
}

pub(crate) fn ai_test(host: &mut dyn SpokeHost, profile_dir: &Path, input: &Value) -> Value {
    match ai_test_inner(host, profile_dir, input) {
        Ok(preview) => json!({ "ok": true, "preview": preview }),
        Err(message) => json!({ "ok": false, "message": message }),
    }
}

fn ai_test_inner(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<String, String> {
    let saved_cfg = load_config_record(host, profile_dir)?;
    let saved = saved_cfg.host_record();
    let draft = if input.is_object() {
        input
    } else {
        &Value::Null
    };

    let auth_mode = match draft["authMode"].as_str() {
        Some(m @ ("api_key" | "chatgpt")) => m,
        _ => saved["authMode"].as_str().unwrap_or("api_key"),
    };
    let chatgpt_model = draft["chatgptModel"]
        .as_str()
        .map(str::trim)
        .unwrap_or_else(|| saved["chatgptModel"].as_str().unwrap_or(""));
    let base_url = draft["baseUrl"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| saved["baseUrl"].as_str().unwrap_or(""));
    let model = draft["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| saved["model"].as_str().unwrap_or(""));
    let api_key = draft["apiKey"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| saved["apiKey"].as_str().unwrap_or(""));

    if auth_mode == "chatgpt" {
        let acct = chatgpt_status(host, profile_dir)?;
        let active_id = acct["activeId"].as_str().unwrap_or("");
        if draft["accountId"].as_str().filter(|s| !s.is_empty()) != Some(active_id)
            || active_id.is_empty()
        {
            return Err(
                "The active ChatGPT account changed. Refresh the connection and test again."
                    .to_owned(),
            );
        }
    } else if api_key.is_empty() {
        return Err("Add an API key in Morrow Mail → AI Setup.".to_owned());
    }

    let merged_cfg = json!({
        "authMode": auth_mode,
        "chatgptModel": chatgpt_model,
        "baseUrl": base_url,
        "model": model,
        "apiKey": api_key,
    });
    let account = chatgpt_status(host, profile_dir)?;
    let initial = consent_snapshot(host, profile_dir).map_err(|e| e.message)?;
    let stamp = initial.stamp().to_owned();
    let request = consent::Request {
        scope: Some("core"),
        stamp: Some(&stamp),
        automatic: false,
    };
    let permit = consent::acquire(
        &initial,
        request,
        || consent::target(&merged_cfg, &account, None),
        false,
        || consent_snapshot(host, profile_dir),
    )
    .map_err(|e| e.message)?;

    let text = if auth_mode == "chatgpt" {
        chatgpt::execute_responses(
            host,
            profile_dir,
            &permit,
            false,
            chatgpt_model,
            &[
                ("developer", "Reply with one short sentence and nothing else."),
                ("user", "Say hello in five words or fewer."),
            ],
        )?
    } else {
        let url = config::completions_url(&merged_cfg["baseUrl"]).map_err(|e| e.message)?;
        let body = json!({
            "model": model,
            "messages": [
                { "role": "system", "content": "Reply with one short sentence and nothing else." },
                { "role": "user", "content": "Say hello in five words or fewer." }
            ],
            "temperature": 0,
            "stream": false
        });
        execute_api_completion(host, profile_dir, &permit, &url, api_key, &body, true)?
    };
    let preview: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    Ok(if preview.is_empty() {
        "The model returned an empty reply.".to_owned()
    } else {
        preview
    })
}

pub(crate) fn ai_list_models(host: &mut dyn SpokeHost, profile_dir: &Path, input: &Value) -> Value {
    match ai_list_models_inner(host, profile_dir, input) {
        Ok((models, Some(choices))) => json!({ "ok": true, "models": models, "choices": choices }),
        Ok((models, None)) => json!({ "ok": true, "models": models }),
        Err(message) => json!({ "ok": false, "message": message }),
    }
}

fn ai_list_models_inner(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    input: &Value,
) -> Result<(Vec<String>, Option<Vec<Value>>), String> {
    let saved_cfg = load_config_record(host, profile_dir)?;
    let saved = saved_cfg.host_record();
    let draft = if input.is_object() {
        input
    } else {
        &Value::Null
    };
    let auth_mode = match draft["authMode"].as_str() {
        Some(m @ ("api_key" | "chatgpt")) => m,
        _ => saved["authMode"].as_str().unwrap_or("api_key"),
    };
    if auth_mode == "chatgpt" {
        let (models, choices) = chatgpt::list_models(host, profile_dir)?;
        return Ok((models, Some(choices)));
    }
    let draft_base_url = draft["baseUrl"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let saved_base_url = saved["baseUrl"].as_str().map(str::trim).unwrap_or("");
    let base_url = draft_base_url.unwrap_or(saved_base_url);
    if base_url.is_empty() {
        return Err("Base URL is required".to_owned());
    }
    let models_endpoint =
        config::models_url(&Value::String(base_url.to_owned())).map_err(|e| e.message)?;
    let parsed_url = Url::parse(&models_endpoint).map_err(|_| "Invalid URL".to_owned())?;
    if !matches!(parsed_url.scheme(), "http" | "https")
        || !parsed_url.username().is_empty()
        || parsed_url.password().is_some_and(|p| !p.is_empty())
        || parsed_url.fragment().is_some_and(|f| !f.is_empty())
    {
        return Err(
            "Use an HTTP(S) AI endpoint without embedded login credentials or a fragment."
                .to_owned(),
        );
    }

    let endpoint_matches_saved = if draft_base_url.is_none() {
        true
    } else if saved_base_url.is_empty() {
        false
    } else {
        config::models_url(&Value::String(saved_base_url.to_owned()))
            .ok()
            .and_then(|u| Url::parse(&u).ok())
            .as_ref()
            == Some(&parsed_url)
    };

    let draft_api_key = draft["apiKey"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let api_key = match draft_api_key {
        Some(key) => key,
        None if endpoint_matches_saved => saved["apiKey"].as_str().unwrap_or(""),
        None => {
            return Err(
                "Enter an API key or save the base URL before loading models from a different endpoint."
                    .to_owned(),
            );
        }
    };
    if api_key.is_empty() {
        return Err("Add an API key in Morrow Mail → AI Setup.".to_owned());
    }

    let (status, payload) = http_get_json_for_host(Some(host), &models_endpoint, api_key)?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}"));
    }
    let mut ids = Vec::new();
    if let Some(rows) = payload["data"].as_array() {
        for row in rows {
            if let Some(id) = row["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !ids.iter().any(|existing| existing == id) {
                    ids.push(id.to_owned());
                }
            }
        }
    }
    Ok((ids, None))
}

pub(crate) fn reply_suggestions(
    host: &mut dyn SpokeHost,
    profile_dir: &Path,
    params: &Value,
) -> Result<Value, Error> {
    let cfg = load_config_record(host, profile_dir).map_err(Error::new)?;
    cfg.require_configured()?;
    let cfg_record = cfg.host_record();

    let automatic =
        params["source"].as_str() == Some("compose-open") || params["background"] == true;
    let initial = consent_snapshot(host, profile_dir)?;
    let host_stamp = initial.stamp().to_owned();
    let request = consent::Request {
        scope: Some("core"),
        stamp: params["consentStamp"].as_str().or(Some(&host_stamp)),
        automatic,
    };
    let account = chatgpt_status(host, profile_dir).map_err(Error::new)?;
    let permit = consent::acquire(
        &initial,
        request,
        || consent::target(cfg_record, &account, None),
        false,
        || consent_snapshot(host, profile_dir),
    )?;

    let email = if params["email"].is_object() {
        &params["email"]
    } else {
        &Value::Null
    };
    let snippet = email["snippet"]
        .as_str()
        .or_else(|| email["text_body"].as_str())
        .unwrap_or("");
    let user_content = json!({
        "subject": email["subject"].as_str().unwrap_or(""),
        "from": email["from"].as_str().unwrap_or(""),
        "snippet": snippet,
    })
    .to_string();

    const SYSTEM_PROMPT: &str =
        "Suggest three short reply prompts for this email. Reply with JSON only: {\"suggestions\":[string,string,string]}.";

    let text = if cfg_record["authMode"] == "chatgpt" {
        let model = cfg_record["chatgptModel"].as_str().unwrap_or("");
        chatgpt::execute_responses(
            host,
            profile_dir,
            &permit,
            automatic,
            model,
            &[("system", SYSTEM_PROMPT), ("user", &user_content)],
        )
        .map_err(Error::new)?
    } else {
        let url = config::completions_url(&cfg_record["baseUrl"])?;
        let api_key = cfg_record["apiKey"].as_str().unwrap_or("");
        let model = cfg_record["model"].as_str().unwrap_or("");
        let body = json!({
            "model": model,
            "messages": [
                {
                    "role": "system",
                    "content": SYSTEM_PROMPT
                },
                {
                    "role": "user",
                    "content": user_content
                }
            ],
            "temperature": 0.4,
            "stream": false
        });
        execute_api_completion(host, profile_dir, &permit, &url, api_key, &body, false)
            .map_err(Error::new)?
    };
    let extracted = extract_json_value(&text).map_err(Error::new)?;
    let list: Vec<Value> = extracted["suggestions"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .take(4)
                .map(|item| {
                    Value::String(
                        item.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| item.to_string()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "suggestions": list }))
}

fn execute_api_completion(
    host: &dyn SpokeHost,
    profile_dir: &Path,
    permit: &consent::Permit,
    url: &str,
    api_key: &str,
    body: &Value,
    require_complete: bool,
) -> Result<String, String> {
    let http_outcome: std::cell::RefCell<Option<(u16, String)>> = std::cell::RefCell::new(None);
    let check_res = provider::check_api_completion(
        false,
        require_complete,
        || permit.check(false, || consent_snapshot(host, profile_dir)),
        || {
            let (status, raw) =
                http_post_json_for_host(Some(host), url, api_key, body).map_err(Error::new)?;
            *http_outcome.borrow_mut() = Some((status, raw));
            Ok(status)
        },
        || {
            let guard = http_outcome.borrow();
            let (_, ref raw) = *guard
                .as_ref()
                .ok_or_else(|| Error::new("Missing response"))?;
            serde_json::from_str::<Value>(raw).map_err(|e| Error::new(e.to_string()))
        },
        || http_outcome.borrow().as_ref().map(|(_, raw)| raw.clone()),
    );
    match check_res {
        Ok(()) => {
            let (_, raw) = http_outcome.into_inner().unwrap_or_default();
            let payload: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            let content = &payload["choices"][0]["message"]["content"];
            if let Some(s) = content.as_str() {
                return Ok(s.to_owned());
            }
            if let Some(parts) = content.as_array() {
                let mut combined = String::new();
                for part in parts {
                    if let Some(s) = part.as_str() {
                        combined.push_str(s);
                    } else if let Some(s) = part["text"].as_str() {
                        combined.push_str(s);
                    }
                }
                return Ok(combined);
            }
            Ok(String::new())
        }
        Err(provider::ApiFailure::Policy(err)) => Err(err.message),
        Err(provider::ApiFailure::Http(units)) => Err(String::from_utf16_lossy(&units)),
    }
}

pub(crate) fn shared_http_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static TOKIO_RT: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    TOKIO_RT
        .get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub(crate) fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    static HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    HTTP_CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(HTTP_CONNECT_TIMEOUT)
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

pub(crate) fn resolve_http_client(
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
    shared_http_client().cloned()
}

pub(crate) fn run_http_future<F, T>(
    host: Option<&dyn SpokeHost>,
    fut: F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>> + Send + 'static,
    T: Send + 'static,
{
    if let Some(handle) = host
        .and_then(SpokeHost::runtime_handle)
        .and_then(|rh| rh.downcast_ref::<tokio::runtime::Handle>().cloned())
    {
        let (tx, rx) = mpsc::sync_channel(1);
        handle.spawn(async move {
            let _ = tx.send(fut.await);
        });
        return rx
            .recv()
            .map_err(|_| "Shared HTTP runtime task ended unexpectedly.".to_owned())?;
    }
    shared_http_runtime()?.block_on(fut)
}

fn http_get_json_for_host(
    host: Option<&dyn SpokeHost>,
    url: &str,
    api_key: &str,
) -> Result<(u16, Value), String> {
    http_get_json_with_timeout_for_host(host, url, api_key, HTTP_TIMEOUT)
}

#[cfg(test)]
fn http_get_json_with_timeout(
    url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<(u16, Value), String> {
    http_get_json_with_timeout_for_host(None, url, api_key, timeout)
}

fn http_get_json_with_timeout_for_host(
    host: Option<&dyn SpokeHost>,
    url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<(u16, Value), String> {
    let client = resolve_http_client(host, url)?;
    let url = url.to_owned();
    let auth = format!("Bearer {api_key}");
    run_http_future(host, async move {
        let resp = client
            .get(&url)
            .timeout(timeout)
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let bytes = read_bounded_bytes(resp).await?;
        let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok((status, val))
    })
}

fn http_post_json_for_host(
    host: Option<&dyn SpokeHost>,
    url: &str,
    api_key: &str,
    body: &Value,
) -> Result<(u16, String), String> {
    http_post_json_with_timeout_for_host(host, url, api_key, body, HTTP_TIMEOUT)
}

#[cfg(test)]
fn http_post_json_with_timeout(
    url: &str,
    api_key: &str,
    body: &Value,
    timeout: Duration,
) -> Result<(u16, String), String> {
    http_post_json_with_timeout_for_host(None, url, api_key, body, timeout)
}

fn http_post_json_with_timeout_for_host(
    host: Option<&dyn SpokeHost>,
    url: &str,
    api_key: &str,
    body: &Value,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let client = resolve_http_client(host, url)?;
    let url = url.to_owned();
    let auth = format!("Bearer {api_key}");
    let payload_bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    run_http_future(host, async move {
        let resp = client
            .post(&url)
            .timeout(timeout)
            .header(reqwest::header::AUTHORIZATION, auth)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload_bytes)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let bytes = read_bounded_bytes(resp).await?;
        let text = String::from_utf8(bytes).map_err(|e| e.to_string())?;
        Ok((status, text))
    })
}

async fn read_bounded_bytes(mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if out.len().saturating_add(chunk.len()) > MAX_HTTP_BYTES {
            return Err("AI response exceeds the output limit".to_owned());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn extract_json_value(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if end > start {
                if let Ok(v) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                    return Ok(v);
                }
            }
        }
    }
    if let Some(start) = trimmed.find('[') {
        if let Some(end) = trimmed.rfind(']') {
            if end > start {
                if let Ok(v) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                    return Ok(v);
                }
            }
        }
    }
    Err("The model did not return JSON".to_owned())
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
pub(crate) fn set_test_endpoints(
    profile_dir: &Path,
    endpoints: Option<chatgpt::TestEndpoints>,
) {
    let _ = with_runtime(profile_dir, |rt| {
        rt.test_endpoints = endpoints;
        rt.discovery = None;
        rt.jwks = None;
    });
}

#[cfg(test)]
pub(crate) fn advance_test_clock(profile_dir: &Path, delta_ms: i64) {
    let _ = with_runtime(profile_dir, |rt| {
        rt.clock_offset_ms = rt.clock_offset_ms.saturating_add(delta_ms);
    });
}

#[cfg(test)]
pub(crate) fn clear_discovery_cache(profile_dir: &Path) {
    let _ = with_runtime(profile_dir, |rt| {
        rt.discovery = None;
        rt.jwks = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::Window;

    struct TempProfile(PathBuf);

    impl TempProfile {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "morrow-rt-{tag}-{}-{}",
                std::process::id(),
                next_seq()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempProfile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    type ReadHook = Box<dyn FnMut() -> Result<Option<String>, String> + Send>;
    type WriteHook = Box<dyn FnMut(&str) -> Result<(), String> + Send>;

    // Wrap read_hook via interior Mutex so SpokeHost::read_secret(&self) can trigger concurrent cancel.
    struct SyncHookedHost {
        profile: PathBuf,
        secrets: Arc<Mutex<HashMap<String, String>>>,
        read_error: Option<String>,
        write_error: Option<String>,
        on_read: Mutex<Option<ReadHook>>,
        on_write: Mutex<Option<WriteHook>>,
        write_calls: Mutex<usize>,
    }

    impl SyncHookedHost {
        fn new(profile: &Path) -> Self {
            Self {
                profile: profile.to_path_buf(),
                secrets: Arc::new(Mutex::new(HashMap::new())),
                read_error: None,
                write_error: None,
                on_read: Mutex::new(None),
                on_write: Mutex::new(None),
                write_calls: Mutex::new(0),
            }
        }
    }

    impl SpokeHost for SyncHookedHost {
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
            if let Some(mut hook) = self.on_read.lock().unwrap().take() {
                if let Some(val) = hook()? {
                    return Ok(Some(val));
                }
            }
            if let Some(ref err) = self.read_error {
                return Err(err.clone());
            }
            Ok(self.secrets.lock().unwrap().get(account).cloned())
        }
        fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
            *self.write_calls.lock().unwrap() += 1;
            if let Some(mut hook) = self.on_write.lock().unwrap().take() {
                hook(secret_json)?;
            }
            if let Some(ref err) = self.write_error {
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

    fn synthetic_login(subject: &str, client_id: &str, refresh: &str) -> chatgpt::VerifiedLogin {
        chatgpt::VerifiedLogin {
            client_id: client_id.to_owned(),
            subject: subject.to_owned(),
            issuer: "https://auth.example.invalid".to_owned(),
            email: format!("{subject}@example.invalid"),
            access_token: chatgpt::SecretString::new(format!("at-{subject}")),
            refresh_token: chatgpt::SecretString::new(refresh.to_owned()),
            id_token: chatgpt::SecretString::new(format!("id-{subject}")),
            scopes: vec![
                "openid".to_owned(),
                "profile".to_owned(),
                "email".to_owned(),
                "offline_access".to_owned(),
                "resource.invoke".to_owned(),
                "chatgpt.tokens.use.direct".to_owned(),
            ],
            expires_at: now_ms() + 3_600_000,
            earliest_refresh_at: 0,
        }
    }

    #[test]
    fn csprng_fails_closed_when_entropy_unavailable() {
        let mut buf = [0u8; 32];
        let err = fill_csprng_bytes_with(&mut buf, |_| Err(getrandom::Error::UNSUPPORTED))
            .unwrap_err();
        assert!(err.contains("CSPRNG"));
        assert_eq!(buf, [0u8; 32]);
    }

    #[test]
    fn r13_s6b_flush_staged_login_retries_after_transient_store_failure_and_clears_on_mismatch_or_cancel(
    ) {
        let profile = TempProfile::new("s6b-staged");
        let mut host = SyncHookedHost::new(&profile.0);

        // 1. Transient read_secret and write_secret failures retain staged_login for retry.
        let seq1 = next_seq();
        with_runtime(&profile.0, |rt| {
            rt.staged_login = Some(chatgpt::StagedLogin {
                seq: seq1,
                login: synthetic_login("sub-1", "cid-1", "rt-1"),
                selected_account_id: None,
            });
        })
        .unwrap();

        host.read_error = Some("keychain temporarily locked".to_owned());
        flush_staged_login_best_effort(&mut host, &profile.0);
        let retained_after_read_err =
            with_runtime(&profile.0, |rt| rt.staged_login.as_ref().map(|s| s.seq)).unwrap();
        assert_eq!(retained_after_read_err, Some(seq1));

        host.read_error = None;
        host.write_error = Some("transient keychain write error".to_owned());
        let inner_err = flush_staged_login_inner(&mut host, &profile.0).unwrap_err();
        assert!(inner_err.contains("transient keychain write error"));
        let retained_after_write_err = with_runtime(&profile.0, |rt| {
            (
                rt.staged_login.as_ref().map(|s| s.seq),
                rt.last_phase.clone(),
            )
        })
        .unwrap();
        assert_eq!(retained_after_write_err.0, Some(seq1));
        assert_eq!(retained_after_write_err.1, "failed");

        // Recovering SecretStore allows flush_staged_login_best_effort + chatgpt_status to succeed.
        host.write_error = None;
        flush_staged_login_best_effort(&mut host, &profile.0);
        let status = chatgpt_status(&host, &profile.0).unwrap();
        assert_eq!(status["connected"], true);
        assert_eq!(status["phase"], "connected");
        assert!(with_runtime(&profile.0, |rt| rt.staged_login.is_none()).unwrap());
        let reg_id = status["activeId"].as_str().unwrap().to_owned();
        let store_after_ok = read_chatgpt_store(&host).unwrap();
        assert_eq!(store_after_ok["registrations"][0]["subject"], "sub-1");

        // 2. Permanent IdentityMismatch clears staged_login so status polls never loop on errors.
        let seq2 = next_seq();
        with_runtime(&profile.0, |rt| {
            rt.staged_login = Some(chatgpt::StagedLogin {
                seq: seq2,
                login: synthetic_login("sub-other", "cid-1", "rt-other"),
                selected_account_id: Some(reg_id.clone()),
            });
        })
        .unwrap();
        let mismatch_err = flush_staged_login_inner(&mut host, &profile.0).unwrap_err();
        assert!(mismatch_err.contains("different account"));
        let (staged_after_mismatch, phase_after_mismatch) = with_runtime(&profile.0, |rt| {
            (rt.staged_login.is_none(), rt.last_phase.clone())
        })
        .unwrap();
        assert!(staged_after_mismatch);
        assert_eq!(phase_after_mismatch, "failed");

        with_runtime(&profile.0, |rt| rt.last_phase = "connected".to_owned()).unwrap();
        flush_staged_login_best_effort(&mut host, &profile.0);
        assert_eq!(
            with_runtime(&profile.0, |rt| rt.last_phase.clone()).unwrap(),
            "connected"
        );

        let seq2_client = next_seq();
        with_runtime(&profile.0, |rt| {
            rt.staged_login = Some(chatgpt::StagedLogin {
                seq: seq2_client,
                login: synthetic_login("sub-other-2", "cid-1", "rt-other-2"),
                selected_account_id: None,
            });
        })
        .unwrap();
        let client_mismatch_err = flush_staged_login_inner(&mut host, &profile.0).unwrap_err();
        assert!(client_mismatch_err.contains("does not match"));
        assert!(with_runtime(&profile.0, |rt| rt.staged_login.is_none()).unwrap());

        // 3. Concurrent chatgpt_cancel during read or write never resurrects cancelled staged_login.
        let seq3 = next_seq();
        with_runtime(&profile.0, |rt| {
            rt.staged_login = Some(chatgpt::StagedLogin {
                seq: seq3,
                login: synthetic_login("sub-1", "cid-1", "rt-3"),
                selected_account_id: Some(reg_id.clone()),
            });
        })
        .unwrap();
        let p_read_cancel = profile.0.clone();
        let writes_before_cancel = *host.write_calls.lock().unwrap();
        *host.on_read.lock().unwrap() = Some(Box::new(move || {
            with_runtime(&p_read_cancel, |rt| {
                rt.staged_login = None;
                rt.last_phase = "cancelled".to_owned();
            })?;
            Ok(None)
        }));
        flush_staged_login_inner(&mut host, &profile.0).unwrap();
        assert_eq!(*host.write_calls.lock().unwrap(), writes_before_cancel);
        assert!(with_runtime(&profile.0, |rt| rt.staged_login.is_none()).unwrap());

        let seq4 = next_seq();
        with_runtime(&profile.0, |rt| {
            rt.staged_login = Some(chatgpt::StagedLogin {
                seq: seq4,
                login: synthetic_login("sub-1", "cid-1", "rt-4"),
                selected_account_id: Some(reg_id),
            });
        })
        .unwrap();
        let p_write_cancel = profile.0.clone();
        *host.on_write.lock().unwrap() = Some(Box::new(move |_| {
            with_runtime(&p_write_cancel, |rt| {
                rt.staged_login = None;
                rt.last_phase = "cancelled".to_owned();
            })?;
            Err("cancelled mid-write".to_owned())
        }));
        let _ = flush_staged_login_inner(&mut host, &profile.0);
        let (staged_after_cancel, phase_after_cancel) = with_runtime(&profile.0, |rt| {
            (rt.staged_login.is_none(), rt.last_phase.clone())
        })
        .unwrap();
        assert!(staged_after_cancel);
        assert_eq!(phase_after_cancel, "cancelled");

        // 4. chatgpt_cancel and chatgpt_sign_out clear staged_login and subsequent flushes stay clean.
        let seq5 = next_seq();
        with_runtime(&profile.0, |rt| {
            rt.staged_login = Some(chatgpt::StagedLogin {
                seq: seq5,
                login: synthetic_login("sub-1", "cid-1", "rt-5"),
                selected_account_id: None,
            });
        })
        .unwrap();
        let cancelled_st = chatgpt_cancel(&host, &profile.0).unwrap();
        assert_eq!(cancelled_st["connected"], true);
        assert!(with_runtime(&profile.0, |rt| rt.staged_login.is_none()).unwrap());

        let seq6 = next_seq();
        with_runtime(&profile.0, |rt| {
            rt.staged_login = Some(chatgpt::StagedLogin {
                seq: seq6,
                login: synthetic_login("sub-1", "cid-1", "rt-6"),
                selected_account_id: None,
            });
        })
        .unwrap();
        let signed_out = chatgpt_sign_out(&mut host, &profile.0, &Value::Null).unwrap();
        assert_eq!(signed_out["connected"], false);
        assert!(with_runtime(&profile.0, |rt| rt.staged_login.is_none()).unwrap());
        flush_staged_login_best_effort(&mut host, &profile.0);
        assert_eq!(
            chatgpt_status(&host, &profile.0).unwrap()["connected"],
            false
        );
    }

    #[test]
    fn shared_http_runtime_and_client_reuse_timeout_and_no_redirect() {
        let rt1 = shared_http_runtime().expect("shared runtime");
        let rt2 = shared_http_runtime().expect("shared runtime");
        assert!(
            std::ptr::eq(rt1, rt2),
            "Tokio runtime must be reused via OnceLock"
        );

        let c1 = shared_http_client().expect("shared client");
        let c2 = shared_http_client().expect("shared client");
        assert!(
            std::ptr::eq(c1, c2),
            "reqwest Client must be reused via OnceLock"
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
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                    );
                } else if first_line.contains("/redir") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/never\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                    );
                }
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        let (get_status, get_val) =
            http_get_json_with_timeout(&format!("{base}/ok"), "k", Duration::from_secs(2)).unwrap();
        assert_eq!(get_status, 200);
        assert_eq!(get_val["ok"], true);

        let (post_status, post_body) = http_post_json_with_timeout(
            &format!("{base}/ok"),
            "k",
            &json!({"ping": 1}),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(post_status, 200);
        assert_eq!(post_body, "{\"ok\":true}");

        let (redir_status, _) =
            http_get_json_with_timeout(&format!("{base}/redir"), "k", Duration::from_secs(2))
                .unwrap();
        assert_eq!(
            redir_status, 302,
            "redirect Policy::none() must be preserved on shared client"
        );

        let slow_err =
            http_get_json_with_timeout(&format!("{base}/slow"), "k", Duration::from_millis(120))
                .expect_err("per-request timeout must abort slow response");
        assert!(!slow_err.is_empty());

        let (after_status, after_val) =
            http_get_json_with_timeout(&format!("{base}/ok"), "k", Duration::from_secs(2)).unwrap();
        assert_eq!(after_status, 200);
        assert_eq!(after_val["ok"], true);

        stop.store(true, Ordering::SeqCst);
        let _ = srv.join();
    }

    #[test]
    fn resolve_http_client_uses_https_only_host_pool_only_for_https_and_allows_local_http() {
        use morrow_ipc_dispatcher::runtime_seam::{HttpClientHandle, RuntimeHandle};
        use std::sync::atomic::AtomicUsize;

        let (handle_tx, handle_rx) = mpsc::sync_channel(1);
        let (rt_stop_tx, rt_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let rt_thread = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = handle_tx.send(rt.handle().clone());
            let _ = rt.block_on(rt_stop_rx);
        });
        let host_handle = handle_rx.recv().unwrap();
        let https_only_client = Arc::new(
            reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        );
        let http_handle_calls = Arc::new(AtomicUsize::new(0));

        struct HttpsOnlyMockHost {
            rt_handle: Arc<tokio::runtime::Handle>,
            https_client: Arc<reqwest::Client>,
            http_handle_calls: Arc<AtomicUsize>,
        }
        impl SpokeHost for HttpsOnlyMockHost {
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

        let host = HttpsOnlyMockHost {
            rt_handle: Arc::new(host_handle),
            https_client: https_only_client,
            http_handle_calls: Arc::clone(&http_handle_calls),
        };

        assert!(resolve_http_client(Some(&host), "https://api.example.invalid/v1/models").is_ok());
        assert_eq!(http_handle_calls.load(Ordering::SeqCst), 1);
        assert!(resolve_http_client(Some(&host), "HTTPS://api.example.invalid/v1/models").is_ok());
        assert_eq!(http_handle_calls.load(Ordering::SeqCst), 2);
        assert!(resolve_http_client(Some(&host), "http://127.0.0.1:11434/v1/models").is_ok());
        assert_eq!(
            http_handle_calls.load(Ordering::SeqCst),
            2,
            "http:// target must not use https_only StandardNoRedirect pool"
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
                if first_line.contains("/redir") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/never\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                    );
                }
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        let (get_status, get_val) = http_get_json_with_timeout_for_host(
            Some(&host),
            &format!("{base}/ok"),
            "k",
            Duration::from_secs(2),
        )
        .expect("local http GET must succeed even when host StandardNoRedirect is https_only");
        assert_eq!(get_status, 200);
        assert_eq!(get_val["ok"], true);

        let (post_status, post_body) = http_post_json_with_timeout_for_host(
            Some(&host),
            &format!("{base}/ok"),
            "k",
            &json!({"ping": 1}),
            Duration::from_secs(2),
        )
        .expect("local http POST must succeed even when host StandardNoRedirect is https_only");
        assert_eq!(post_status, 200);
        assert_eq!(post_body, "{\"ok\":true}");

        let (redir_status, _) = http_get_json_with_timeout_for_host(
            Some(&host),
            &format!("{base}/redir"),
            "k",
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(redir_status, 302);
        assert_eq!(
            http_handle_calls.load(Ordering::SeqCst),
            2,
            "local http requests must stay on Policy::none fallback client"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = srv.join();
        let _ = rt_stop_tx.send(());
        let _ = rt_thread.join();
    }

    #[test]
    fn with_runtime_caches_canonical_key_and_preserves_symlink_retargeting() {
        let profile_a = TempProfile::new("canon-cache-a");
        let canonical_a = fs::canonicalize(&profile_a.0).unwrap();

        let nonce_first = with_runtime(&profile_a.0, |rt| rt.nonce.clone()).unwrap();
        let calls_for = |p: &Path| {
            RUNTIMES
                .get_or_init(|| Mutex::new(RuntimeStore::new()))
                .lock()
                .unwrap()
                .canonicalize_calls_by_dir
                .get(p)
                .copied()
                .unwrap_or(0)
        };
        assert_eq!(calls_for(&profile_a.0), 1);

        // Repeated calls with either the original path or its canonical path must reuse the cache.
        for _ in 0..5 {
            assert_eq!(
                with_runtime(&profile_a.0, |rt| rt.nonce.clone()).unwrap(),
                nonce_first
            );
            assert_eq!(
                with_runtime(&canonical_a, |rt| rt.nonce.clone()).unwrap(),
                nonce_first
            );
        }
        assert_eq!(
            calls_for(&profile_a.0),
            1,
            "repeated with_runtime calls on regular profile dirs must not re-run fs::canonicalize"
        );
        if canonical_a != profile_a.0 {
            assert_eq!(
                calls_for(&canonical_a),
                0,
                "already-canonical profile key must hit runtimes map directly without fs::canonicalize"
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let profile_b = TempProfile::new("canon-cache-b");
            let nonce_b = with_runtime(&profile_b.0, |rt| rt.nonce.clone()).unwrap();
            assert_ne!(nonce_first, nonce_b);

            let sym_root = TempProfile::new("canon-cache-sym");
            let sym_path = sym_root.0.join("profile-link");
            symlink(&profile_a.0, &sym_path).unwrap();
            assert_eq!(
                with_runtime(&sym_path, |rt| rt.nonce.clone()).unwrap(),
                nonce_first
            );

            // Retargeting the symlink must immediately resolve to profile_b without stale cache hits.
            fs::remove_file(&sym_path).unwrap();
            symlink(&profile_b.0, &sym_path).unwrap();
            assert_eq!(
                with_runtime(&sym_path, |rt| rt.nonce.clone()).unwrap(),
                nonce_b
            );
        }
    }

    #[test]
    fn callback_listener_expires_without_locking_global_runtimes() {
        let profile = TempProfile::new("listener-no-global-lock");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let listener_stop = Arc::new(AtomicBool::new(false));

        // Hold the global RUNTIMES mutex while the listener polls until expiry.
        // If the listener tried to lock RUNTIMES to check expiry, joining would time out.
        let lock = RUNTIMES.get_or_init(|| Mutex::new(RuntimeStore::new()));
        let _guard = lock.lock().unwrap();
        let handle = spawn_chatgpt_callback_listener(
            listener,
            profile.0.clone(),
            addr.to_string(),
            now_ms().saturating_add(45),
            cancel_flag,
            listener_stop,
        )
        .expect("listener thread should spawn");

        let (done_tx, done_rx) = mpsc::channel();
        let joiner = thread::spawn(move || {
            handle.join().unwrap();
            let _ = done_tx.send(());
        });

        assert!(
            done_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "callback listener must exit on local now_ms() expiry without acquiring RUNTIMES"
        );
        drop(_guard);
        joiner.join().unwrap();
    }
}
