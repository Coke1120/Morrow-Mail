//! Configuration policy for an already decoded file and captured environment.

use crate::{consent, js, Error};
use serde::Serialize;
use serde_json::{json, Value};

pub const DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
pub const DEFAULT_MODEL: &str = "grok-4.7";

// This record contains the key. Only PublicConfig is a public response.
pub struct Config(Value);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicConfig<'a> {
    pub base_url: &'a str,
    pub model: &'a str,
    pub has_key: bool,
    pub key_hint: Vec<u16>,
    pub auth_mode: &'a str,
    pub chatgpt_model: &'a str,
}

pub struct PreparedSave {
    pub config: Config,
    pub invalidate_chatgpt_requests: bool,
}

fn field<'a>(file: &'a Value, name: &str) -> &'a str {
    file[name].as_str().map_or("", js::trim)
}

fn fallback<'a>(value: &'a str, default: &'a str) -> &'a str {
    if value.is_empty() {
        default
    } else {
        value
    }
}

fn file_mode(file: &Value) -> &'static str {
    if file["authMode"] == "chatgpt" {
        "chatgpt"
    } else {
        "api_key"
    }
}

pub fn load(file: &Value, env: &Value) -> Config {
    let env_key = fallback(
        env["MORROW_AI_API_KEY"].as_str().unwrap_or(""),
        env["XAI_API_KEY"].as_str().unwrap_or(""),
    );
    Config(json!({
        "baseUrl": fallback(field(env, "MORROW_AI_BASE_URL"), fallback(field(file, "baseUrl"), DEFAULT_BASE_URL)),
        "model": fallback(field(env, "MORROW_AI_MODEL"), fallback(field(file, "model"), DEFAULT_MODEL)),
        "apiKey": fallback(js::trim(env_key), field(file, "apiKey")),
        "authMode": file_mode(file),
        "chatgptModel": field(file, "chatgptModel"),
    }))
}

impl Config {
    /// Private host data, including credentials. Use `public` for a display response.
    pub fn host_record(&self) -> &Value {
        &self.0
    }

    pub fn public(&self) -> PublicConfig<'_> {
        let key = self.0["apiKey"].as_str().unwrap_or("");
        let key_length = key.encode_utf16().count();
        let mut key_hint = Vec::new();
        if !key.is_empty() {
            key_hint = vec![0x2022; 4];
            if key_length > 4 {
                key_hint.extend(key.encode_utf16().skip(key_length - 4));
            }
        }
        PublicConfig {
            base_url: self.0["baseUrl"].as_str().unwrap_or(""),
            model: self.0["model"].as_str().unwrap_or(""),
            has_key: !key.is_empty(),
            key_hint,
            auth_mode: self.0["authMode"].as_str().unwrap_or(""),
            chatgpt_model: self.0["chatgptModel"].as_str().unwrap_or(""),
        }
    }

    pub fn require_configured(&self) -> Result<(), Error> {
        if self.0["authMode"] != "chatgpt" && self.0["apiKey"] == "" {
            return Err(Error::coded(
                "ai-unconfigured",
                "Add an API key in Morrow Mail → AI Setup.",
            ));
        }
        Ok(())
    }
}

/// Normalize and validate the next file record before the host commits it.
pub fn prepare_save(file: &Value, input: &Value, account: &Value) -> Result<PreparedSave, Error> {
    let auth_mode = match input.get("authMode") {
        None => file_mode(file),
        Some(mode) if mode == "api_key" => "api_key",
        Some(mode) if mode == "chatgpt" => "chatgpt",
        _ => return Err(Error::new("Choose API key or ChatGPT authentication.")),
    };
    let required = |name, default| {
        let draft = &input[name];
        if js::truthy(draft) {
            js::string(Some(draft)).map(|text| js::trim(&text).to_owned())
        } else {
            Ok(fallback(field(file, name), default).to_owned())
        }
    };
    let base_url = required("baseUrl", DEFAULT_BASE_URL)?;
    let model = required("model", DEFAULT_MODEL)?;
    let chatgpt_model = input["chatgptModel"]
        .as_str()
        .map_or_else(|| field(file, "chatgptModel"), js::trim);
    if base_url.is_empty() {
        return Err(Error::new("Base URL is required"));
    }
    if model.is_empty() {
        return Err(Error::new("Model id is required"));
    }
    let config = Config(json!({
        "baseUrl": base_url,
        "model": model,
        "apiKey": fallback(field(input, "apiKey"), field(file, "apiKey")),
        "authMode": auth_mode,
        "chatgptModel": chatgpt_model,
    }));
    consent::target(config.host_record(), account, None)?;
    Ok(PreparedSave {
        config,
        invalidate_chatgpt_requests: auth_mode != file_mode(file)
            || chatgpt_model != field(file, "chatgptModel"),
    })
}

fn endpoint(base: &Value, suffix: &str) -> Result<String, Error> {
    let mut base = js::text(base)?;
    base.truncate(base.trim_end_matches('/').len());
    if !base.ends_with(suffix) {
        base.push_str(suffix);
    }
    Ok(base)
}

pub fn completions_url(base: &Value) -> Result<String, Error> {
    endpoint(base, "/chat/completions")
}

pub fn models_url(base: &Value) -> Result<String, Error> {
    endpoint(base, "/models")
}
