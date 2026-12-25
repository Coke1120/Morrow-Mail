use morrow_ipc_bridge::{EventChannel, SendChannel};
use morrow_ipc_dispatcher::{
    dedicated::classify_payload, max_payload_bytes as dispatcher_max_payload_bytes, route,
    Operation, Owner, Rejection, Window,
};
use serde_json::Value;

pub fn admit(window: Window, id: Option<u64>, request: &Value) -> Result<Owner, &'static str> {
    let op_str = request["operation"].as_str();
    match (op_str, id) {
        (Some("subscribe"), Some(1..)) => {
            let channel = request["channel"]
                .as_str()
                .ok_or("Invalid bridge request")?;
            if EventChannel::try_from(channel)
                .is_ok_and(|ev| morrow_ipc_dispatcher::subscribe_allowed(window, ev))
            {
                return Ok(Owner::Bus);
            }
            return Err("Unsupported channel");
        }
        (Some("unsubscribe"), None) => {
            if request
                .get("subscriptionId")
                .and_then(Value::as_u64)
                .is_some()
            {
                return Ok(Owner::Bus);
            }
            return Err("Invalid payload");
        }
        (Some("navigate"), None) => return Ok(Owner::Bus),
        _ => {}
    }

    let channel = request["channel"]
        .as_str()
        .ok_or("Invalid bridge request")?;
    let operation = match (op_str, id) {
        (Some("invoke"), Some(1..)) => Operation::Invoke,
        (Some("send"), None) => Operation::Send,
        _ => return Err("Invalid bridge request"),
    };
    let payload = match request.get("payload") {
        None | Some(Value::Null) => classify_payload(channel, None, 0),
        Some(value) => classify_payload(channel, Some(value), 1),
    }
    .map_err(|error| match error {
        Rejection::UnsupportedChannel => "Unsupported channel",
        Rejection::InvalidPayload => "Invalid payload",
    })?;
    let owner = route(window, operation, channel, payload).map_err(|error| match error {
        Rejection::UnsupportedChannel => "Unsupported channel",
        Rejection::InvalidPayload => "Invalid payload",
    })?;

    if operation == Operation::Send {
        let allowed = matches!(
            (window, SendChannel::try_from(channel).ok()),
            (Window::Compose, Some(SendChannel::ComposeAllowClose))
                | (
                    Window::Main,
                    Some(
                        SendChannel::HostUpdateStartupReady
                            | SendChannel::HostUpdatePrepared
                            | SendChannel::AppQuitScheduledShown
                            | SendChannel::AppQuitScheduledChoice
                    ),
                )
        );
        if !allowed {
            return Err("Unsupported channel");
        }
    }
    if owner == Owner::Compose && matches!(window, Window::Translate) {
        return Err("Unsupported channel");
    }
    Ok(owner)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn max_payload_bytes(channel: &str) -> usize {
    dispatcher_max_payload_bytes(channel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::{
        DEFAULT_MAX_PAYLOAD_BYTES, LARGE_MAX_PAYLOAD_BYTES, MEDIUM_MAX_PAYLOAD_BYTES,
    };
    use serde_json::json;

    #[test]
    fn wire_operation_and_role_must_match() {
        use Window::*;
        let request = |operation, channel| json!({ "operation": operation, "channel": channel });
        let close = request("send", "compose:allowClose");
        assert_eq!(admit(Compose, None, &close), Ok(Owner::Compose));
        assert_eq!(admit(Main, None, &close), Err("Unsupported channel"));
        assert_eq!(
            admit(Compose, Some(1), &close),
            Err("Invalid bridge request")
        );
        assert_eq!(
            admit(Compose, Some(1), &request("invoke", "compose:allowClose")),
            Err("Unsupported channel")
        );
        let bytes = request("invoke", "receipt-pdf:bytes");
        for source in [Main, Reader, Compose, Translate] {
            assert_eq!(admit(source, Some(1), &bytes), Err("Unsupported channel"));
        }
        assert_eq!(admit(ReceiptPdf, Some(1), &bytes), Ok(Owner::ReceiptPdf));
        let mut invalid = bytes;
        invalid["payload"] = json!({});
        assert_eq!(admit(ReceiptPdf, Some(1), &invalid), Err("Invalid payload"));
        assert_eq!(
            admit(ReceiptPdf, Some(1), &request("invoke", "mail:listAccounts")),
            Err("Unsupported channel")
        );
        assert_eq!(
            admit(Main, Some(1), &request("invoke", "reader:smokeStatus")),
            Err("Unsupported channel")
        );
        assert_eq!(
            admit(Main, Some(1), &request("subscribe", "mail:emailsUpdated")),
            Ok(Owner::Bus)
        );
        assert_eq!(
            admit(Main, Some(1), &request("subscribe", "unknown:event")),
            Err("Unsupported channel")
        );
        // Secondary windows enforce explicit subscribe & invoke whitelists through admit().
        assert_eq!(
            admit(Reader, Some(1), &request("subscribe", "mail:bodyUpdated")),
            Ok(Owner::Bus)
        );
        assert_eq!(
            admit(Reader, Some(1), &request("subscribe", "compose:requestClose")),
            Err("Unsupported channel")
        );
        assert_eq!(
            admit(Compose, Some(1), &request("subscribe", "compose:requestClose")),
            Ok(Owner::Bus)
        );
        assert_eq!(
            admit(Compose, Some(1), &request("subscribe", "mail:bodyUpdated")),
            Err("Unsupported channel")
        );
        assert_eq!(
            admit(Reader, Some(1), &request("invoke", "mail:send")),
            Err("Unsupported channel")
        );
        assert_eq!(
            admit(Compose, Some(1), &request("invoke", "mail:delete")),
            Err("Unsupported channel")
        );
        for ch in [
            "calendar:list",
            "emailBrain:fixCategory",
            "emailBrain:fixItem",
            "mail:listFromCache",
        ] {
            assert_eq!(max_payload_bytes(ch), MEDIUM_MAX_PAYLOAD_BYTES, "{ch}");
        }
        assert_eq!(
            max_payload_bytes("translate:report"),
            LARGE_MAX_PAYLOAD_BYTES
        );
        assert_eq!(
            max_payload_bytes("mail:upsertDraft"),
            LARGE_MAX_PAYLOAD_BYTES
        );
        assert_eq!(
            max_payload_bytes("mail-list:copyAsTable"),
            LARGE_MAX_PAYLOAD_BYTES
        );
        assert_eq!(
            max_payload_bytes("receipt-pdf:save"),
            DEFAULT_MAX_PAYLOAD_BYTES
        );
        assert_eq!(
            max_payload_bytes("mail:getSyncStatus"),
            DEFAULT_MAX_PAYLOAD_BYTES
        );
    }
}
