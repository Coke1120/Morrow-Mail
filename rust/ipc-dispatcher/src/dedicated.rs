use morrow_ipc_bridge::{InvokeChannel, Request, SendChannel, Surface};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{route, Operation, Owner, Payload, Rejection, Window};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QuitChoice {
    Quit,
    Stay,
    View,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedicatedDescriptor {
    pub method: &'static str,
    pub operation: Operation,
    pub channel: &'static str,
    pub owner: Owner,
}

pub fn renderer_methods() -> Vec<DedicatedDescriptor> {
    Surface::Renderer
        .methods()
        .iter()
        .map(|&(method, request)| match request {
            Request::Invoke(ch) => DedicatedDescriptor {
                method,
                operation: Operation::Invoke,
                channel: ch.as_str(),
                owner: route(Window::Main, Operation::Invoke, ch.as_str(), Payload::None)
                    .unwrap_or(Owner::Bus),
            },
            Request::Send(ch) => DedicatedDescriptor {
                method,
                operation: Operation::Send,
                channel: ch.as_str(),
                owner: match ch {
                    SendChannel::ComposeAllowClose => Owner::Compose,
                    _ => Owner::Main,
                },
            },
        })
        .collect()
}

pub fn classify_payload(
    channel: &str,
    arg: Option<&Value>,
    argc: usize,
) -> Result<Payload, Rejection> {
    if argc == 0 {
        return Ok(Payload::None);
    }
    if argc != 1 {
        return Err(Rejection::InvalidPayload);
    }
    let Some(value) = arg else {
        return Ok(Payload::Empty);
    };
    if value.is_null() {
        return Ok(Payload::Empty);
    }
    if value.is_string() {
        return Ok(Payload::String);
    }
    let Some(obj) = value.as_object() else {
        return Ok(Payload::Other);
    };
    if matches!(
        channel,
        "host:updatePrepared" | "app:quitScheduledShown" | "app:quitScheduledChoice"
    ) && obj.get("nonce").and_then(Value::as_str).is_some()
    {
        if channel == "host:updatePrepared" && obj.get("ok").is_some_and(Value::is_boolean) {
            return Ok(Payload::UpdatePreparation);
        }
        if channel == "app:quitScheduledShown" {
            return Ok(Payload::QuitShown);
        }
        if channel == "app:quitScheduledChoice"
            && obj
                .get("choice")
                .and_then(Value::as_str)
                .is_some_and(|c| matches!(c, "quit" | "stay" | "view"))
        {
            return Ok(Payload::QuitChoice);
        }
    }
    Ok(Payload::Object)
}

pub fn dispatch_with_arg(
    window: Window,
    operation: Operation,
    channel: &str,
    arg: Option<&Value>,
    argc: usize,
) -> Result<Owner, Rejection> {
    let payload = classify_payload(channel, arg, argc)?;
    route(window, operation, channel, payload)
}

pub fn open_email_for_reader_payload(payload: &Value) -> Value {
    let mut map = payload.as_object().cloned().unwrap_or_default();
    map.insert("bindReaderLocalLink".into(), Value::Bool(true));
    Value::Object(map)
}

pub fn parse_quit_scheduled_shown(payload: &Value) -> Result<String, Rejection> {
    payload
        .as_object()
        .and_then(|obj| obj.get("nonce"))
        .and_then(Value::as_str)
        .filter(|nonce| !nonce.is_empty())
        .map(str::to_owned)
        .ok_or(Rejection::InvalidPayload)
}

pub fn parse_quit_scheduled_choice(payload: &Value) -> Result<(String, QuitChoice), Rejection> {
    let obj = payload.as_object().ok_or(Rejection::InvalidPayload)?;
    let nonce = obj
        .get("nonce")
        .and_then(Value::as_str)
        .filter(|nonce| !nonce.is_empty())
        .ok_or(Rejection::InvalidPayload)?;
    let choice = match obj.get("choice").and_then(Value::as_str) {
        Some("quit") => QuitChoice::Quit,
        Some("stay") => QuitChoice::Stay,
        Some("view") => QuitChoice::View,
        _ => return Err(Rejection::InvalidPayload),
    };
    Ok((nonce.to_owned(), choice))
}

pub fn parse_update_prepared(payload: &Value) -> Result<(String, bool), Rejection> {
    let obj = payload.as_object().ok_or(Rejection::InvalidPayload)?;
    let nonce = obj
        .get("nonce")
        .and_then(Value::as_str)
        .filter(|nonce| !nonce.is_empty())
        .ok_or(Rejection::InvalidPayload)?;
    let ok = obj
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or(Rejection::InvalidPayload)?;
    Ok((nonce.to_owned(), ok))
}

pub fn method_summary() -> Value {
    json!({
        "renderer": renderer_methods(),
        "aiSetupCount": Surface::AiSetup.methods().len(),
        "receiptPdfCount": Surface::ReceiptPdf.methods().len(),
        "extraDedicated": [
            { "channel": InvokeChannel::MailListCopyAsTable.as_str(), "owner": Owner::Main },
            { "channel": InvokeChannel::ReaderPrivateChecklist.as_str(), "owner": Owner::Reader },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_all_15_dedicated_methods_and_quit_update_payloads() {
        assert_eq!(renderer_methods().len(), 15);
        assert_eq!(
            dispatch_with_arg(
                Window::Main,
                Operation::Send,
                "app:quitScheduledShown",
                Some(&json!({ "nonce": "abc" })),
                1
            ),
            Ok(Owner::Main)
        );
        assert_eq!(
            parse_quit_scheduled_choice(&json!({ "nonce": "abc", "choice": "view" })),
            Ok(("abc".into(), QuitChoice::View))
        );
        assert_eq!(
            parse_quit_scheduled_choice(&json!({ "nonce": "", "choice": "quit" })),
            Err(Rejection::InvalidPayload)
        );
        assert_eq!(
            dispatch_with_arg(
                Window::Compose,
                Operation::Send,
                "compose:allowClose",
                None,
                0
            ),
            Ok(Owner::Compose)
        );
        assert_eq!(
            dispatch_with_arg(
                Window::Reader,
                Operation::Invoke,
                "reader:arrangePair",
                None,
                0
            ),
            Ok(Owner::Reader)
        );
        assert_eq!(
            open_email_for_reader_payload(&json!({ "accountId": "a1", "emailId": "m1" })),
            json!({ "accountId": "a1", "emailId": "m1", "bindReaderLocalLink": true })
        );
    }
}
