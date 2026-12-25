#![forbid(unsafe_code)]

//! Route the bundled preload wire API. The desktop host authenticates the
//! current document and retains the feature handlers and their permissions.

pub mod cancel;
pub mod dedicated;
pub mod domain;
pub mod event_bus;
pub mod recipients;
pub mod runtime_seam;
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
        let event = surface.subscribe(channel).map_err(|_| UnsupportedChannel)?;
        if !subscribe_allowed(window, event) {
            return Err(UnsupportedChannel);
        }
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
        if !dedicated(Request::Send(channel)) || !send_allowed(window, channel) {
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
    if !invoke_allowed(window, invoke) {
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
        HostChatgptCallback | HostChatgptSelect => payload == Payload::String,
        HostAiSaveConfig | HostAiConsentGrant | HostChatgptPreferences => {
            payload == Payload::Object
        }
        _ => true,
    };
    if !valid {
        return Err(InvalidPayload);
    }

    Ok(invoke_owner(invoke))
}

pub fn subscribe_allowed(window: Window, event: EventChannel) -> bool {
    match window {
        Window::Translate => matches!(
            event,
            EventChannel::TranslateUpdate | EventChannel::MailTranslateEvent
        ),
        Window::Main | Window::Reader | Window::Compose => true,
        Window::AiSetup | Window::ReceiptPdf => false,
    }
}

fn send_allowed(window: Window, channel: SendChannel) -> bool {
    matches!(
        (window, channel),
        (Window::Compose, SendChannel::ComposeAllowClose)
            | (
                Window::Main,
                SendChannel::HostUpdateStartupReady
                    | SendChannel::HostUpdatePrepared
                    | SendChannel::AppQuitScheduledShown
                    | SendChannel::AppQuitScheduledChoice
            )
    )
}

fn invoke_allowed(window: Window, invoke: InvokeChannel) -> bool {
    use InvokeChannel::*;
    match window {
        Window::AiSetup | Window::ReceiptPdf => true,
        Window::Translate => matches!(
            invoke,
            TranslatePullSeed
                | ConfigGetTheme
                | MorrowConfigGetAccent
                | MorrowConfigGetTranslateTargetLanguage
                | MailTranslateStart
                | MailTranslateCancel
        ),
        Window::Main => !matches!(invoke, ReaderPullSeed),
        Window::Reader => match invoke_owner(invoke) {
            Owner::Reader | Owner::Bus | Owner::Translate => true,
            Owner::Compose => matches!(invoke, ComposeOpen | ComposePullSeed | ComposeSetTitle),
            Owner::Main | Owner::AiSetup | Owner::ReceiptPdf | Owner::Event => false,
        },
        Window::Compose => match invoke_owner(invoke) {
            Owner::Compose | Owner::Bus => true,
            Owner::Reader => matches!(invoke, ReaderOpen),
            Owner::Translate => matches!(invoke, TranslatePullSeed),
            Owner::Main | Owner::AiSetup | Owner::ReceiptPdf | Owner::Event => false,
        },
    }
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
    fn enforces_window_role_perimeter_and_ai_payload_shapes_across_windows() {
        let call = |window, operation, channel, payload| route(window, operation, channel, payload);

        // Window::Translate is locked to translate:pullSeed, theme/accent/target-lang reads, and mail:translate*.
        // Translate is a consumer window: translate:open and translate:report belong to producers (Main/Reader).
        assert_eq!(
            call(Window::Translate, Operation::Invoke, "translate:pullSeed", Payload::None),
            Ok(Owner::Translate)
        );
        for allowed in [
            "config:getTheme",
            "morrow:configGetAccent",
            "morrow:configGetTranslateTargetLanguage",
            "mail:translateStart",
            "mail:translateCancel",
        ] {
            assert_eq!(
                call(Window::Translate, Operation::Invoke, allowed, Payload::Object),
                Ok(Owner::Bus),
                "expected Translate to allow {allowed}"
            );
        }
        for blocked in [
            "host:updateInstall",
            "mail-list:copyAsTable",
            "compose:open",
            "compose:pullSeed",
            "compose:setTitle",
            "reader:pullSeed",
            "reader:privateChecklist",
            "mail:send",
            "host:aiSaveConfig",
            "translate:open",
            "translate:report",
        ] {
            assert_eq!(
                call(Window::Translate, Operation::Invoke, blocked, Payload::Object),
                Err(Rejection::UnsupportedChannel),
                "expected Translate to reject {blocked}"
            );
        }

        // Legitimate cross-role producer / probe channels used by renderer & desktop smoke.
        for (win, channel, payload, owner) in [
            (Window::Main, "translate:open", Payload::Object, Owner::Translate),
            (Window::Main, "translate:report", Payload::Object, Owner::Translate),
            (Window::Main, "translate:pullSeed", Payload::None, Owner::Translate),
            (Window::Main, "compose:pullSeed", Payload::None, Owner::Compose),
            (Window::Main, "compose:setTitle", Payload::String, Owner::Compose),
            (Window::Reader, "translate:open", Payload::Object, Owner::Translate),
            (Window::Reader, "translate:report", Payload::Object, Owner::Translate),
            (Window::Reader, "translate:pullSeed", Payload::None, Owner::Translate),
            (Window::Reader, "compose:open", Payload::Object, Owner::Compose),
            (Window::Reader, "compose:pullSeed", Payload::None, Owner::Compose),
            (Window::Reader, "compose:setTitle", Payload::String, Owner::Compose),
            (Window::Compose, "reader:open", Payload::Object, Owner::Reader),
            (Window::Compose, "translate:pullSeed", Payload::None, Owner::Translate),
        ] {
            assert_eq!(
                call(win, Operation::Invoke, channel, payload),
                Ok(owner),
                "expected {win:?} to allow {channel}"
            );
        }

        // Cross-role Invoke isolation for Main / Reader / Compose.
        for (win, blocked) in [
            (Window::Main, "reader:pullSeed"),
            (Window::Reader, "host:updateInstall"),
            (Window::Reader, "mail-list:copyAsTable"),
            (Window::Reader, "compose:translateSelection"),
            (Window::Reader, "host:aiSaveConfig"),
            (Window::Compose, "host:updateInstall"),
            (Window::Compose, "mail-list:copyAsTable"),
            (Window::Compose, "reader:pullSeed"),
            (Window::Compose, "reader:privateChecklist"),
            (Window::Compose, "translate:open"),
            (Window::Compose, "translate:report"),
            (Window::Compose, "host:aiSaveConfig"),
        ] {
            assert_eq!(
                call(win, Operation::Invoke, blocked, Payload::String),
                Err(Rejection::UnsupportedChannel),
                "expected {win:?} to reject {blocked}"
            );
        }

        // Send channels are strictly scoped to their owning window.
        assert_eq!(
            call(Window::Main, Operation::Send, "compose:allowClose", Payload::None),
            Err(Rejection::UnsupportedChannel)
        );
        assert_eq!(
            call(Window::Compose, Operation::Send, "host:updateStartupReady", Payload::None),
            Err(Rejection::UnsupportedChannel)
        );

        // Subscribe perimeter (D1-A): Window::Translate is locked to translate events only,
        // while Main / Reader / Compose preserve their existing subscription permissions.
        for allowed in ["translate:update", "mail:translate:event"] {
            assert_eq!(
                call(Window::Translate, Operation::Subscribe, allowed, Payload::None),
                Ok(Owner::Event),
                "expected Translate to allow subscribe {allowed}"
            );
            assert_eq!(
                call(Window::Translate, Operation::Subscribe, allowed, Payload::Object),
                Err(Rejection::InvalidPayload),
                "expected Translate to reject non-none payload for {allowed}"
            );
        }
        for blocked in [
            "mail:bodyUpdated",
            "mail:emailsUpdated",
            "aiDraftWrite:event",
            "emailBrain:updated",
            "mail:accountsUpdated",
            "mail:actionsSettled",
            "host:updateState",
            "compose:requestClose",
            "reader:openFailed",
            "nativeAgent:homeUpdated",
            "timeline:progress",
        ] {
            assert_eq!(
                call(Window::Translate, Operation::Subscribe, blocked, Payload::None),
                Err(Rejection::UnsupportedChannel),
                "expected Translate to reject subscribe {blocked}"
            );
            assert_eq!(
                call(Window::Translate, Operation::Subscribe, blocked, Payload::Object),
                Err(Rejection::UnsupportedChannel),
                "expected Translate to reject subscribe {blocked} before payload check"
            );
        }
        for win in [Window::Main, Window::Reader, Window::Compose] {
            for ch in [
                "translate:update",
                "mail:translate:event",
                "mail:bodyUpdated",
                "mail:emailsUpdated",
                "aiDraftWrite:event",
                "emailBrain:updated",
            ] {
                assert_eq!(
                    call(win, Operation::Subscribe, ch, Payload::None),
                    Ok(Owner::Event),
                    "expected {win:?} to keep subscribe permission for {ch}"
                );
            }
        }
        for win in [Window::AiSetup, Window::ReceiptPdf] {
            assert_eq!(
                call(win, Operation::Subscribe, "translate:update", Payload::None),
                Err(Rejection::UnsupportedChannel),
                "expected {win:?} to reject subscribe"
            );
        }

        // AI config/consent/ChatGPT payload shapes are enforced on Window::Main as well as Window::AiSetup.
        for ch in ["host:aiSaveConfig", "host:aiConsentGrant", "host:chatgptPreferences"] {
            assert_eq!(
                call(Window::Main, Operation::Invoke, ch, Payload::Empty),
                Err(Rejection::InvalidPayload),
                "expected Main to reject non-object for {ch}"
            );
            assert_eq!(
                call(Window::Main, Operation::Invoke, ch, Payload::Object),
                Ok(Owner::AiSetup),
                "expected Main to allow object for {ch}"
            );
        }
        for ch in ["host:chatgptCallback", "host:chatgptSelect"] {
            assert_eq!(
                call(Window::Main, Operation::Invoke, ch, Payload::Object),
                Err(Rejection::InvalidPayload),
                "expected Main to reject non-string for {ch}"
            );
            assert_eq!(
                call(Window::Main, Operation::Invoke, ch, Payload::String),
                Ok(Owner::AiSetup),
                "expected Main to allow string for {ch}"
            );
        }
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
