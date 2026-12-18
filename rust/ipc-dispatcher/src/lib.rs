#![forbid(unsafe_code)]

//! Route the bundled preload wire API. The desktop host authenticates the
//! current document and retains the feature handlers and their permissions.

pub mod dedicated;
pub mod domain;
pub mod event_bus;
pub mod recipients;
pub mod session;
pub mod spoke;

pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 4096;
pub const LARGE_MAX_PAYLOAD_BYTES: usize = 38_000_000;

/// Returns the maximum admitted bridge JSON payload size in bytes for `channel`.
pub fn max_payload_bytes(channel: &str) -> usize {
    let Ok(invoke) = InvokeChannel::try_from(channel) else {
        return DEFAULT_MAX_PAYLOAD_BYTES;
    };
    use InvokeChannel::*;
    if matches!(
        invoke,
        ComposeOpen
            | ComposeSetTitle
            | ComposeTranslateSelection
            | TranslateOpen
            | TranslateReport
            | MailTranslateStart
            | MailPrepareSummary
            | MailSummarizeEmail
            | MailPrepareDraft
            | MailPrepareForward
            | MailDsnRedraft
            | MailUpsertDraft
            | MailSaveTemplate
            | MailUpsertSignature
            | MailScheduleSend
            | MailEditScheduled
            | MailSend
            | MailUploadAttachment
            | MailPreviewAttachedMessage
            | MailDownloadAttachment
            | MailDownloadAttachmentsZip
            | MailAttachmentSaveList
            | MailFetchAttachmentBytes
            | MailPreviewAttachmentData
            | MailOpenAttachmentExternally
            | MailTransferToLocal
            | MailMoveLocalMessage
            | MailExportLocalMessage
            | MailExportLocalMbox
            | MailReviewForwardOriginals
            | MailStageForwardOriginals
            | MailSaveInboxRule
            | MailVacationPut
            | MailListCopyAsTable
            | MailMarkReadBatch
            | MailToggleStarBatch
            | MailArchiveBatch
            | MailDeleteBatch
            | MailMoveToFolder
            | MailUndoRemoval
            | MailRestoreScheduled
            | MailImportGoogleOauth
            | HostGetDebugLog
            | AiDraftWriteStart
            | AiDraftWriteReplySuggestions
            | HostAiSaveConfig
            | HostAiTest
            | EmailBrainSaveComposeSettings
            | EmailBrainSaveCustomSkill
            | EmailBrainAddWritingRule
            | EmailBrainSetWritingRule
            | EmailBrainSaveCategories
            | EmailBrainAddCategoryViaPrompt
            | EmailBrainRunSkill
            | MorrowConfigSetSidebarCollapsedFolders
            | NativeAgentChat
            | NativeAgentMemorySet
            | NativeAgentTriage
            | TimelinePrepare
            | TimelineGenerate
            | TimelineExport
            | CalendarCreateEvent
            | CalendarUpdateEvent
            | BotDraftComposeSeed
            | BotSetupText
            | ReaderPrivateChecklist
    ) {
        LARGE_MAX_PAYLOAD_BYTES
    } else {
        DEFAULT_MAX_PAYLOAD_BYTES
    }
}

pub use morrow_ipc_bridge::{ErrorEnvelope, EventChannel};
use morrow_ipc_bridge::{InvokeChannel, Request, SendChannel, Surface};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Window {
    Main,
    Reader,
    Compose,
    Translate,
    AiSetup,
    ReceiptPdf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Operation {
    Invoke,
    Send,
    Subscribe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Payload {
    None,
    Empty,
    String,
    Object,
    Other,
    UpdatePreparation,
    QuitShown,
    QuitChoice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Owner {
    Bus,
    Main,
    Reader,
    Compose,
    Translate,
    AiSetup,
    ReceiptPdf,
    Event,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Rejection {
    UnsupportedChannel,
    InvalidPayload,
}

pub fn route(
    window: Window,
    operation: Operation,
    channel: &str,
    payload: Payload,
) -> Result<Owner, Rejection> {
    use InvokeChannel::*;
    use Rejection::*;
    use SendChannel::*;

    let surface = match window {
        Window::AiSetup => Surface::AiSetup,
        Window::ReceiptPdf => Surface::ReceiptPdf,
        _ => Surface::Renderer,
    };
    if operation == Operation::Subscribe {
        surface.subscribe(channel).map_err(|_| UnsupportedChannel)?;
        return if payload == Payload::None {
            Ok(Owner::Event)
        } else {
            Err(InvalidPayload)
        };
    }
    let dedicated = |request| {
        surface
            .methods()
            .iter()
            .any(|(_, method)| *method == request)
    };
    if operation == Operation::Send {
        let channel = SendChannel::try_from(channel).map_err(|_| UnsupportedChannel)?;
        if !dedicated(Request::Send(channel)) {
            return Err(UnsupportedChannel);
        }
        let expected = match channel {
            ComposeAllowClose => Payload::None,
            HostUpdateStartupReady => Payload::None,
            HostUpdatePrepared => Payload::UpdatePreparation,
            AppQuitScheduledShown => Payload::QuitShown,
            AppQuitScheduledChoice => Payload::QuitChoice,
        };
        return if payload == expected {
            Ok(send_owner(channel))
        } else {
            Err(InvalidPayload)
        };
    }

    let invoke = InvokeChannel::try_from(channel).map_err(|_| UnsupportedChannel)?;
    if surface.invoke(channel).is_err() && !dedicated(Request::Invoke(invoke)) {
        return Err(UnsupportedChannel);
    }

    // The generic renderer can pass one structured-clone argument (including
    // undefined). Feature handlers still validate its domain-specific fields.
    let empty = matches!(payload, Payload::None | Payload::Empty);
    let valid = match invoke {
        ReaderArrangePair | ReceiptPdfBytes | ReceiptPdfReady | ReceiptPdfSave
        | ReceiptPdfCancel => payload == Payload::None,
        ReaderPullSeed
        | ComposePullSeed
        | TranslatePullSeed
        | HostAiGetConfig
        | HostAiConsentStatus
        | HostAiConsentRevoke
        | HostChatgptStatus
        | HostChatgptCancel
        | HostChatgptResumeUsage => empty,
        ComposeSetTitle => payload == Payload::String,
        HostChatgptCallback | HostChatgptSelect if matches!(window, Window::AiSetup) => {
            payload == Payload::String
        }
        HostAiSaveConfig | HostAiConsentGrant | HostChatgptPreferences
            if matches!(window, Window::AiSetup) =>
        {
            payload == Payload::Object
        }
        _ => true,
    };
    if !valid {
        return Err(InvalidPayload);
    }

    Ok(invoke_owner(invoke))
}

pub(crate) fn send_owner(channel: SendChannel) -> Owner {
    match channel {
        SendChannel::ComposeAllowClose => Owner::Compose,
        SendChannel::HostUpdateStartupReady
        | SendChannel::HostUpdatePrepared
        | SendChannel::AppQuitScheduledShown
        | SendChannel::AppQuitScheduledChoice => Owner::Main,
    }
}

pub(crate) fn invoke_owner(invoke: InvokeChannel) -> Owner {
    use InvokeChannel::*;
    match invoke {
        ComposeOpen | ComposePullSeed | ComposeSetTitle | ComposeTranslateSelection => {
            Owner::Compose
        }
        ReaderOpen
        | ReaderPullSeed
        | ReaderArrangePair
        | ReaderCopyLocalMessageLink
        | ReaderPrivateChecklist
        | ReaderClearLocalMessageLink => Owner::Reader,
        TranslateOpen | TranslatePullSeed | TranslateReport => Owner::Translate,
        ReceiptPdfBytes | ReceiptPdfReady | ReceiptPdfSave | ReceiptPdfCancel => Owner::ReceiptPdf,
        HostUpdateGetState | HostUpdateCheck | HostUpdateInstall | HostUpdateManual
        | MailListCopyAsTable => Owner::Main,
        _ if Surface::AiSetup
            .methods()
            .iter()
            .any(|(_, method)| *method == Request::Invoke(invoke)) =>
        {
            Owner::AiSetup
        }
        _ => Owner::Bus,
    }
}

/// Normalize only a public error explicitly selected by its feature handler.
pub fn normalize_error(error: &Value) -> ErrorEnvelope {
    ErrorEnvelope::normalize(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_direction_role_and_payload_mismatches() {
        let call = |window, operation, channel, payload| route(window, operation, channel, payload);
        assert_eq!(
            call(
                Window::Main,
                Operation::Invoke,
                "receipt-pdf:save",
                Payload::None
            ),
            Err(Rejection::UnsupportedChannel)
        );
        assert_eq!(
            call(
                Window::AiSetup,
                Operation::Invoke,
                "mail:openEmail",
                Payload::Object
            ),
            Err(Rejection::UnsupportedChannel)
        );
        assert_eq!(
            call(
                Window::Main,
                Operation::Send,
                "host:updatePrepared",
                Payload::Object
            ),
            Err(Rejection::InvalidPayload)
        );
        assert_eq!(
            call(
                Window::ReceiptPdf,
                Operation::Invoke,
                "receipt-pdf:bytes",
                Payload::Object
            ),
            Err(Rejection::InvalidPayload)
        );
    }

    #[test]
    fn normalizes_only_public_standard_errors() {
        let public =
            json!({"code": "rate_limit", "message": "Try again", "status": 429, "retryable": true});
        assert_eq!(
            json!(normalize_error(&public)),
            json!({"success": false, "error": public})
        );
        assert_eq!(
            json!(normalize_error(&json!({"status": -1, "retryable": "true"}))),
            json!({"success": false, "error": {
                "code": "ipc-error", "message": "Request failed", "status": 0, "retryable": false
            }})
        );
    }

    #[test]
    fn max_payload_bytes_unlocks_large_channels_without_opening_small_channels() {
        for ch in [
            "compose:open",
            "mail:upsertDraft",
            "mail:uploadAttachment",
            "mail-list:copyAsTable",
            "nativeAgent:chat",
            "nativeAgent:memorySet",
            "emailBrain:addWritingRule",
            "emailBrain:setWritingRule",
            "emailBrain:addCategoryViaPrompt",
            "mail:markReadBatch",
            "mail:toggleStarBatch",
            "mail:archiveBatch",
            "mail:deleteBatch",
            "mail:moveLocalMessage",
            "mail:moveToFolder",
            "mail:reviewForwardOriginals",
            "mail:stageForwardOriginals",
            "mail:undoRemoval",
            "mail:restoreScheduled",
            "mail:importGoogleOauth",
            "host:getDebugLog",
            "emailBrain:saveComposeSettings",
            "morrow:configSetSidebarCollapsedFolders",
            "timeline:prepare",
            "reader:privateChecklist",
            "mail:attachmentSaveList",
            "mail:downloadAttachment",
            "mail:fetchAttachmentBytes",
            "mail:previewAttachmentData",
            "mail:openAttachmentExternally",
        ] {
            let cap = max_payload_bytes(ch);
            assert_eq!(cap, LARGE_MAX_PAYLOAD_BYTES, "{ch}");
            assert!(cap > DEFAULT_MAX_PAYLOAD_BYTES, "{ch}");
        }
        for ch in [
            "mail:listAccounts",
            "receipt-pdf:save",
            "nativeAgent:sendChat",
            "nativeAgent:saveMemory",
            "emailBrain:saveRules",
            "receipt-pdf:prepare",
            "unknown:channel",
        ] {
            assert_eq!(max_payload_bytes(ch), DEFAULT_MAX_PAYLOAD_BYTES, "{ch}");
        }
    }
}
