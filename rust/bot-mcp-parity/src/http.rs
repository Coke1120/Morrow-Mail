use crate::{strict_json, uuid};
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;

pub const CALL_PATH: &str = "/api/bot/v1/call";
const API_VERSION: &str = "1.0";
const MARKER: &str = r#"{"com.coke1120.morrow-mail/bot-access":[{"readBridge":true}]}"#;
const MAX_RESPONSE_BYTES: usize = 128 * 1024;

fn contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!("../../bot-server/contract.json"))
            .expect("built-in bridge contract")
    })
}

fn status_for(code: &str) -> Option<u16> {
    contract()["errors"][code]["status"]
        .as_u64()
        .map(|n| n as u16)
}

fn is_write(operation: &str) -> bool {
    contract()["operations"][operation]["requestId"] == "required-uuid"
}

pub struct BridgeCall {
    pub body: String,
    pub authorization: String,
    pub content_type: &'static str,
    pub accept: &'static str,
    pub capability_marker: &'static str,
    pub timeout: Duration,
}

pub(crate) fn validate_token(token: &str) -> Result<(), &'static str> {
    let Some((key, secret)) = token
        .strip_prefix("mmb_v1_")
        .and_then(|s| s.split_once('.'))
    else {
        return Err("TOKEN_FILE_UNAVAILABLE");
    };
    let safe = |value: &str| {
        value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if !(8..=32).contains(&key.len())
        || !(40..=80).contains(&secret.len())
        || !safe(key)
        || !safe(secret)
    {
        return Err("TOKEN_FILE_UNAVAILABLE");
    }
    Ok(())
}

/// Build the MCP adapter's POST request from an already-read private credential.
pub fn prepare_call(
    token: &str,
    installation: &str,
    operation: &str,
    id: &str,
    params: &Value,
) -> Result<BridgeCall, &'static str> {
    validate_token(token)?;
    if !uuid(installation) || !uuid(id) {
        return Err("INVALID_REQUEST");
    }
    let spec = &contract()["operations"][operation];
    let body = json!({
        "apiVersion": API_VERSION,
        "installationId": installation.to_ascii_lowercase(),
        "operation": operation,
        "requestId": id,
        "params": params,
    })
    .to_string();
    if body.len() as u64 > spec["requestBytes"].as_u64().unwrap_or(8192) {
        return Err("REQUEST_TOO_LARGE");
    }
    Ok(BridgeCall {
        body,
        authorization: format!("Bearer {token}"),
        content_type: "application/json; charset=utf-8",
        accept: "application/json",
        capability_marker: MARKER,
        timeout: Duration::from_millis(spec["responseTimeoutMs"].as_u64().unwrap_or(5000)),
    })
}

pub struct BridgeReply {
    value: Value,
    operation: String,
    request_id: String,
}

impl BridgeReply {
    pub fn value(&self) -> &Value {
        &self.value
    }

    pub(crate) fn matches_call(&self, operation: &str, request_id: &str) -> bool {
        self.operation == operation && self.request_id == request_id
    }
}

/// Accept only a bridge envelope bound to this request and paired installation.
pub fn verify_reply(
    operation: &str,
    installation: &str,
    id: &str,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<BridgeReply, &'static str> {
    let failure = if is_write(operation) {
        "WRITE_OUTCOME_UNCONFIRMED"
    } else {
        "LOCAL_BRIDGE_UNAVAILABLE"
    };
    if (300..400).contains(&status)
        || body.len() > MAX_RESPONSE_BYTES
        || !content_type
            .split(';')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("application/json"))
    {
        return Err(failure);
    }

    // shortcut: Rust strings reject lone surrogate escapes, preserve them only if required by a caller.
    let value = strict_json::parse(body, 24).map_err(|_| failure)?;
    let Some(ok) = value["ok"].as_bool() else {
        return Err(failure);
    };
    let request = value.get("requestId");
    let paired = value.get("installationId");
    let installation = installation.to_ascii_lowercase();
    let installation_matches = paired.and_then(Value::as_str) == Some(installation.as_str());
    if value["apiVersion"] != API_VERSION
        || !(request.and_then(Value::as_str) == Some(id) || !ok && request == Some(&Value::Null))
    {
        return Err(failure);
    }
    if ok {
        if status != 200 || !installation_matches {
            return Err(failure);
        }
    } else {
        let code = value["error"]["code"].as_str().ok_or(failure)?;
        let mismatch =
            code == "INSTALLATION_MISMATCH" && paired.and_then(Value::as_str).is_some_and(uuid);
        if status_for(code) != Some(status)
            || !(installation_matches || paired == Some(&Value::Null) || mismatch)
        {
            return Err(failure);
        }
    }
    Ok(BridgeReply {
        value,
        operation: operation.to_owned(),
        request_id: id.to_owned(),
    })
}
