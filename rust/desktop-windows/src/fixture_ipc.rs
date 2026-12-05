use morrow_ipc_bridge::{InvokeChannel, SendChannel};
use morrow_ipc_dispatcher::{
    dedicated::classify_payload, route, Operation, Owner, Rejection, Window,
};
use serde_json::Value;

pub fn admit(window: Window, id: Option<u64>, request: &Value) -> Result<Owner, &'static str> {
    let channel = request["channel"]
        .as_str()
        .ok_or("Invalid bridge request")?;
    let operation = match (request["operation"].as_str(), id) {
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
                    Some(SendChannel::HostUpdateStartupReady | SendChannel::HostUpdatePrepared),
                )
        );
        if !allowed {
            return Err("Unsupported channel");
        }
    }
    if owner == Owner::Compose && matches!(window, Window::Translate) {
        return Err("Unsupported channel");
    }
    // The shared fixture handlers retain their narrower role, mode and payload allowlists.
    Ok(owner)
}

pub fn large_request(channel: &str) -> bool {
    use InvokeChannel::*;
    matches!(
        InvokeChannel::try_from(channel),
        Ok(ComposeOpen
            | ComposeSetTitle
            | ComposeTranslateSelection
            | TranslateOpen
            | TranslateReport
            | MailTranslateStart
            | AiDraftWriteStart)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert!(large_request("translate:report"));
        assert!(large_request("mail:translateStart"));
        assert!(large_request("compose:translateSelection"));
        assert!(large_request("aiDraftWrite:start"));
        assert!(!large_request("receipt-pdf:save"));
        assert!(!large_request("mail:getSyncStatus"));
    }
}
