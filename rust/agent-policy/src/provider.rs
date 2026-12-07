//! Classification of captured API and ChatGPT responses.

use crate::{js, Error};
use serde::Serialize;
use serde_json::Value;

const USAGE_LIMIT: &str = "subscription_sharing_usage_limit_exceeded";

fn safe_code(value: Option<&Value>) -> &str {
    value
        .and_then(Value::as_str)
        .filter(|value| safe(value))
        .unwrap_or("")
}

fn safe(value: &str) -> bool {
    (1..=100).contains(&value.len())
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"_.-".contains(&ch))
}

fn help(code: &str, status: Option<u16>) -> String {
    let message = match code {
        USAGE_LIMIT => "ChatGPT usage limit reached. Open Manage usage in ChatGPT settings. New requests are paused until you explicitly retry there.",
        "subscription_sharing_usage_unavailable" => "ChatGPT usage availability is temporarily unavailable. Retry later.",
        "subscription_sharing_user_unavailable" => "ChatGPT account or workspace is temporarily unavailable. Retry later.",
        "subscription_sharing_user_not_eligible" => "This ChatGPT account or workspace is not eligible for plan usage. Check its plan and policy in ChatGPT settings.",
        "subscription_sharing_unsupported_capability" => "ChatGPT does not support this model or capability. Refresh the model list and choose an available model.",
        "subscription_sharing_route_not_supported" => "ChatGPT plan usage does not support this request route.",
        "subscription_sharing_invalid_user" => "ChatGPT could not validate this account. Check the connection and sign in again if it was revoked.",
        "chatpass_v2_scope_not_authorized" => "ChatGPT plan permission is missing. Enable plan usage by signing in again.",
        "chatpass_v2_invalid_authorization_context" => "ChatGPT plan authorization was not accepted. Check the connection and permissions.",
        // The host's help table is a plain object, so inherited names take precedence too.
        "__proto__" => "[object Object]",
        "constructor" => "function Object() { [native code] }",
        "__defineGetter__" | "__defineSetter__" | "__lookupGetter__" | "__lookupSetter__" |
        "hasOwnProperty" | "isPrototypeOf" | "propertyIsEnumerable" | "toLocaleString" |
        "toString" | "valueOf" => return format!("function {code}() {{ [native code] }}"),
        _ => match status {
            Some(401) => "ChatGPT did not accept the credentials. Check the selected account and permissions; sign in again if revoked.",
            Some(403) => "ChatGPT policy or permission prevents this request. Check plan eligibility, workspace policy and region.",
            Some(429) => "ChatGPT is rate limited. Retry later or check Manage usage.",
            Some(503) => "ChatGPT routing is temporarily unavailable. Retry later.",
            _ => "ChatGPT could not complete the request. Retry or check the connection.",
        }
    };
    message.into()
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum BodyShape {
    Keys(Vec<String>),
    Type(&'static str),
}

fn body_shape(payload: Option<&Value>) -> BodyShape {
    let kind = match payload {
        Some(Value::Object(map)) => {
            return BodyShape::Keys(
                js::keys(map)
                    .into_iter()
                    .filter(|key| safe(key))
                    .take(20)
                    .cloned()
                    .collect(),
            );
        }
        Some(Value::Array(list)) => {
            return BodyShape::Keys((0..list.len().min(20)).map(|n| n.to_string()).collect())
        }
        Some(Value::String(_)) => "string",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Null) => "object",
        None => "undefined",
    };
    BodyShape::Type(kind)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderError {
    pub message: String,
    pub code: String,
    pub status: Option<u16>,
    pub request_id: String,
    pub param: String,
    pub body_shape: BodyShape,
}

impl ProviderError {
    pub fn pause_usage(&self) -> bool {
        self.code == USAGE_LIMIT
    }
}

/// Provider message text and arbitrary payload values never enter these diagnostics.
pub fn provider_error(
    payload: Option<&Value>,
    status: Option<u16>,
    request_id: Option<&str>,
) -> ProviderError {
    let source = payload.map(|payload| js::or(&payload["error"], payload));
    let code = safe_code(match source {
        Some(value) if value.is_string() => Some(value),
        _ => source.and_then(|source| source.get("code")),
    });
    let status = status.filter(|status| *status != 0);
    let request_id = request_id.filter(|id| safe(id)).unwrap_or("");
    let mut message = help(code, status);
    if !code.is_empty() {
        message.push_str(&format!(" ({code})"));
    }
    if let Some(status) = status {
        message.push_str(&format!(" [HTTP {status}]"));
    }
    if !request_id.is_empty() {
        message.push_str(&format!(" Request {request_id}."));
    }
    ProviderError {
        message,
        code: if code.is_empty() {
            "chatgpt_request_failed"
        } else {
            code
        }
        .into(),
        status,
        request_id: request_id.into(),
        param: safe_code(source.and_then(|source| source.get("param"))).into(),
        body_shape: body_shape(payload),
    }
}

#[derive(Clone, Copy)]
pub struct RequestIds<'a> {
    pub openai: Option<&'a str>,
    pub fallback: Option<&'a str>,
}

impl<'a> RequestIds<'a> {
    fn preferred(self) -> Option<&'a str> {
        self.openai.filter(|id| !id.is_empty()).or(self.fallback)
    }
}

/// If JSON decoding failed, pass None. Transport supplies the HTTP status.
pub fn chatgpt_http_error(
    payload: Option<&Value>,
    status: u16,
    ids: RequestIds<'_>,
) -> ProviderError {
    provider_error(
        Some(payload.unwrap_or(&Value::Null)),
        Some(status),
        ids.preferred(),
    )
}

#[derive(Debug)]
pub enum StreamFailure {
    Policy(Error),
    Provider(Box<ProviderError>),
}

pub enum StreamEvent {
    Continue,
    Delta(String),
    Completed,
}

#[derive(Default)]
pub struct Stream {
    completed: bool,
    bytes: usize,
}

impl Stream {
    pub fn start(has_body: bool, content_type: Option<&str>) -> Result<Self, Error> {
        if !has_body || !content_type.is_some_and(|kind| kind.contains("text/event-stream")) {
            return Err(Error::new(
                "ChatGPT returned an invalid or empty event stream.",
            ));
        }
        Ok(Self::default())
    }

    /// Pass the data from a single decoded SSE frame after the transport recheck.
    pub fn event(
        &mut self,
        data: &str,
        status: u16,
        ids: RequestIds<'_>,
        max_output_bytes: Option<usize>,
        recheck: impl FnOnce() -> Result<(), Error>,
    ) -> Result<StreamEvent, StreamFailure> {
        let fail = |message| StreamFailure::Policy(Error::new(message));
        if self.completed || data.is_empty() || data == "[DONE]" {
            return Ok(StreamEvent::Continue);
        }
        let payload: Value = serde_json::from_str(data)
            .map_err(|_| fail("ChatGPT returned a malformed stream event."))?;
        recheck().map_err(StreamFailure::Policy)?;
        if payload.is_null() {
            return Err(fail("Cannot read properties of null (reading 'type')"));
        }
        let response = &payload["response"];
        match payload["type"].as_str() {
            Some("response.failed" | "error") => Err(StreamFailure::Provider(Box::new(
                chatgpt_http_error(Some(js::or(response, &payload)), status, ids),
            ))),
            Some("response.incomplete") => {
                Err(fail("ChatGPT response was incomplete. Retry when ready."))
            }
            Some("response.refusal.delta") => Err(fail("ChatGPT declined this request.")),
            Some("response.completed") => {
                if js::truthy(&response["status"]) && response["status"] != "completed" {
                    return Err(fail("ChatGPT response did not complete successfully."));
                }
                self.completed = true;
                Ok(StreamEvent::Completed)
            }
            Some("response.output_text.delta") => {
                let Some(delta) = payload["delta"].as_str() else {
                    return Ok(StreamEvent::Continue);
                };
                self.bytes += delta.len();
                if max_output_bytes.is_some_and(|limit| limit != 0 && self.bytes > limit) {
                    return Err(fail("AI response exceeds the output limit"));
                }
                Ok(StreamEvent::Delta(delta.into()))
            }
            _ => Ok(StreamEvent::Continue),
        }
    }

    pub fn finish(&self) -> Result<(), Error> {
        if !self.completed {
            return Err(Error::new(
                "ChatGPT stream ended without a completed response. Retry when ready.",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum ApiFailure {
    Policy(Error),
    Http(Vec<u16>),
}

impl From<Error> for ApiFailure {
    fn from(error: Error) -> Self {
        Self::Policy(error)
    }
}

fn api_http_message(status: u16, text: Option<String>) -> Vec<u16> {
    // The legacy API route collapses whitespace without trimming.
    const LIMIT: usize = 280;
    let mut preview = Vec::new();
    let mut in_space = false;
    for ch in text.as_deref().unwrap_or("").chars() {
        let space = js::whitespace(ch);
        if !space || !in_space {
            let ch = if space { ' ' } else { ch };
            preview.extend(
                ch.encode_utf16(&mut [0; 2])
                    .iter()
                    .copied()
                    .take(LIMIT - preview.len()),
            );
            if preview.len() == LIMIT {
                break;
            }
        }
        in_space = space;
    }
    if preview.is_empty() {
        js::units(&format!("HTTP {status}"), 280)
    } else {
        preview
    }
}

/// Error precedence for the API completion route. Callbacks provide synthetic
/// or captured outcomes at each checkpoint. A failing path stops there.
pub fn check_api_completion(
    detailed: bool,
    require_complete: bool,
    mut recheck: impl FnMut() -> Result<(), Error>,
    response: impl FnOnce() -> Result<u16, Error>,
    read_json: impl FnOnce() -> Result<Value, Error>,
    read_http_error: impl FnOnce() -> Option<String>,
) -> Result<(), ApiFailure> {
    recheck()?; // the client enters the admitted operation
    recheck()?; // the API transport is about to send
    let status = response()?;
    recheck()?; // a late HTTP outcome cannot outlive the permitted request
    if !(200..300).contains(&status) {
        if detailed {
            return Err(Error::new("AI request failed").into());
        }
        return Err(ApiFailure::Http(api_http_message(
            status,
            read_http_error(),
        )));
    }
    let payload = read_json()?;
    recheck()?;
    let choice = payload["choices"]
        .get(0)
        .or_else(|| payload["choices"].get("0"));
    if let Some(reason) = choice.and_then(|choice| choice.get("finish_reason")) {
        if require_complete && js::truthy(reason) && reason != "stop" {
            return Err(Error::coded("ai-incomplete", "The model returned an incomplete response. Try again or review the selected model in AI settings.").into());
        }
    }
    if detailed && payload.is_null() {
        return Err(Error::new("Cannot read properties of null (reading 'usage')").into());
    }
    recheck()?; // the client is about to return a successful result
    Ok(())
}
