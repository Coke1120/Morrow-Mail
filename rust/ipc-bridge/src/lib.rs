#![forbid(unsafe_code)]

//! Channel admission for the bundled preload APIs. Window identity, payload
//! validation and feature dispatch belong to the calling desktop host.

mod registry;

pub use registry::{EventChannel, InvokeChannel, SendChannel};

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Renderer,
    AiSetup,
    ReceiptPdf,
}

impl Surface {
    /// Admit only channels that the surface exposes through its generic invoke.
    pub fn invoke(self, channel: &str) -> Result<InvokeChannel, UnsupportedChannel> {
        if self == Self::Renderer {
            let channel = InvokeChannel::try_from(channel)?;
            if InvokeChannel::GENERIC.contains(&channel) {
                return Ok(channel);
            }
        }
        Err(UnsupportedChannel)
    }

    pub fn subscribe(self, channel: &str) -> Result<EventChannel, UnsupportedChannel> {
        if self == Self::Renderer {
            return EventChannel::try_from(channel);
        }
        Err(UnsupportedChannel)
    }

    pub const fn methods(self) -> &'static [(&'static str, Request)] {
        match self {
            Self::Renderer => registry::RENDERER_METHODS,
            Self::AiSetup => registry::AI_SETUP_METHODS,
            Self::ReceiptPdf => registry::RECEIPT_PDF_METHODS,
        }
    }

    pub fn method(self, name: &str) -> Result<Request, UnsupportedChannel> {
        self.methods()
            .iter()
            .find_map(|&(method, request)| (method == name).then_some(request))
            .ok_or(UnsupportedChannel)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Invoke(InvokeChannel),
    Send(SendChannel),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedChannel;

impl std::fmt::Display for UnsupportedChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unsupported channel")
    }
}

impl std::error::Error for UnsupportedChannel {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorEnvelope {
    success: bool,
    pub error: ErrorDetails,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorDetails {
    pub code: String,
    pub message: String,
    pub status: u16,
    pub retryable: bool,
}

impl ErrorEnvelope {
    /// Normalize a public service error value, such as the inner `error`
    /// field of an Electron failure. Only use on commands with this envelope.
    /// Leave transport rejections and feature-specific replies to their owners.
    pub fn normalize(error: &Value) -> Self {
        let code = error["code"].as_str().filter(|code| !code.is_empty());
        let message = error
            .as_str()
            .or_else(|| error["message"].as_str())
            .filter(|message| !message.is_empty());
        Self {
            success: false,
            error: ErrorDetails {
                code: code.unwrap_or("ipc-error").into(),
                message: message.unwrap_or("Request failed").into(),
                status: error["status"]
                    .as_u64()
                    .and_then(|status| u16::try_from(status).ok())
                    .unwrap_or_default(),
                retryable: error["retryable"].as_bool().unwrap_or_default(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn admission_keeps_transports_and_surfaces_separate() {
        use Surface::{AiSetup, ReceiptPdf, Renderer};

        assert_eq!(
            Renderer.invoke("reader:open"),
            Ok(InvokeChannel::ReaderOpen)
        );
        assert_eq!(
            Renderer.invoke("reader:arrangePair"),
            Err(UnsupportedChannel)
        );
        assert_eq!(
            Renderer.method("arrangeReaderPair"),
            Ok(Request::Invoke(InvokeChannel::ReaderArrangePair))
        );
        assert_eq!(
            Renderer.method("replyUpdatePreparation"),
            Ok(Request::Send(SendChannel::HostUpdatePrepared))
        );
        assert_eq!(
            Renderer.invoke("host:updatePrepared"),
            Err(UnsupportedChannel)
        );
        assert_eq!(
            Renderer.subscribe("mail:bodyUpdated"),
            Ok(EventChannel::MailBodyUpdated)
        );
        assert_eq!(Renderer.invoke("mail:bodyUpdated"), Err(UnsupportedChannel));
        assert_eq!(
            Renderer.subscribe("mail:openEmail"),
            Err(UnsupportedChannel)
        );
        assert_eq!(
            Renderer.invoke("mail:unregistered"),
            Err(UnsupportedChannel)
        );
        assert_eq!(
            Renderer.invoke("receipt-pdf:bytes"),
            Err(UnsupportedChannel)
        );
        assert_eq!(Renderer.method("bytes"), Err(UnsupportedChannel));
        assert_eq!(
            ReceiptPdf.method("bytes"),
            Ok(Request::Invoke(InvokeChannel::ReceiptPdfBytes))
        );
        assert_eq!(
            AiSetup.method("get"),
            Ok(Request::Invoke(InvokeChannel::HostAiGetConfig))
        );
        assert_eq!(AiSetup.invoke("host:aiGetConfig"), Err(UnsupportedChannel));
        assert_eq!(AiSetup.method("bytes"), Err(UnsupportedChannel));
        assert_eq!(
            ReceiptPdf.subscribe("mail:bodyUpdated"),
            Err(UnsupportedChannel)
        );
        assert_eq!(ReceiptPdf.method("consentGrant"), Err(UnsupportedChannel));
    }

    #[test]
    fn standard_error_preserves_public_fields_and_fills_legacy_defaults() {
        let public = json!({
            "code": "temporary", "message": "Try again", "status": 429, "retryable": true
        });
        assert_eq!(
            serde_json::to_value(ErrorEnvelope::normalize(&public)).unwrap(),
            json!({ "success": false, "error": public })
        );
        for (source, code, message) in [
            (json!({"code": "disabled"}), "disabled", "Request failed"),
            (json!("Unavailable"), "ipc-error", "Unavailable"),
            (
                json!({"status": -1, "retryable": "true", "message": 0}),
                "ipc-error",
                "Request failed",
            ),
            (Value::Null, "ipc-error", "Request failed"),
        ] {
            assert_eq!(
                serde_json::to_value(ErrorEnvelope::normalize(&source)).unwrap(),
                json!({ "success": false, "error": {
                    "code": code, "message": message, "status": 0, "retryable": false
                } })
            );
        }
    }
}
