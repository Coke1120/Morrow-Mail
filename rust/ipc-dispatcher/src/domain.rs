use morrow_ipc_bridge::{ErrorEnvelope, InvokeChannel};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DomainPolicy {
    SettingGet(&'static str),
    SettingSet(&'static str),
    CredentialFreeBoot,
    CredentialFreeMailRead,
    CredentialFreeBotRead,
    CredentialFreeAssist,
    LocalMessageAndWindow,
    DeferredLocalBatch2,
    CredentialOrProviderWrite,
}

impl DomainPolicy {
    pub const fn is_credential_free_admitted(self) -> bool {
        !matches!(
            self,
            Self::DeferredLocalBatch2 | Self::CredentialOrProviderWrite
        )
    }
}

pub fn error_envelope(code: &str, message: &str) -> ErrorEnvelope {
    ErrorEnvelope::normalize(&json!({
        "code": code,
        "message": message,
        "status": 0,
        "retryable": false,
    }))
}

pub fn envelope_ok(data: Value) -> Value {
    json!({ "success": true, "data": data })
}

pub fn envelope_result(result: Result<Value, ErrorEnvelope>) -> Value {
    match result {
        Ok(data) => envelope_ok(data),
        Err(err) => json!(err),
    }
}

pub fn wrap_live_result(result: Result<Value, ErrorEnvelope>) -> Value {
    json!({ "value": envelope_result(result) })
}

pub fn wrap_live_error(message: &str) -> Value {
    json!({ "error": message })
}

pub fn setting_get_key(channel: &str) -> Option<&'static str> {
    Some(match channel {
        "config:getTheme" => "theme",
        "morrow:configGetAccent" => "accent",
        "morrow:configGetTimeFormat" => "timeFormat",
        "morrow:configGetDateFormat" => "dateFormat",
        "morrow:configGetTranslateTargetLanguage" => "translateTargetLanguage",
        "morrow:configGetConversationViewEnabled" => "conversationView",
        "morrow:configGetAutoLoadRemoteImages" => "remoteImages",
        "morrow:configGetUndoSendDelaySeconds" => "undoSendDelaySeconds",
        "morrow:configGetSnoozeEffective" => "snooze",
        "morrow:configGetAiWriteAutoOpenOnReply" => "aiWriteAutoOpenOnReply",
        "morrow:configGetShowFolderChips" => "showFolderChips",
        "morrow:configGetSidebarGmailFoldersExpanded" => "sidebarGmailFoldersExpanded",
        "morrow:configGetSidebarOutlookFoldersExpanded" => "sidebarOutlookFoldersExpanded",
        "morrow:configGetMarkReadCompletesAgentTodos" => "markReadCompletesAgentTodos",
        "morrow:configGetSidebarCollapsedFolders" => "sidebarCollapsedFolders",
        "morrow:configGetSidebarAccountFoldersExpanded" => "sidebarAccountFoldersExpanded",
        "morrow:configGetComposeQuoteWidth" => "composeQuoteWidth",
        "morrow:configGetBrainRefreshCadence" => "brainRefreshCadence",
        "morrow:configGetSyncHorizonDays" => "syncHorizonDays",
        "morrow:configGetCompactMessageList" => "compactMessageList",
        "morrow:configGetMailNotificationsEnabled" => "mailNotificationsEnabled",
        "morrow:configGetMailNotificationPreview" => "mailNotificationPreview",
        "morrow:configGetDefaultScheduleDelayMinutes" => "defaultScheduleDelayMinutes",
        "morrow:configGetLayoutPanes" => "layoutPanes",
        "morrow:configGetMailView" => "mailView",
        "morrow:configGetMailColumnOrder" => "mailColumnOrder",
        "morrow:configGetMailColumnWidths" => "mailColumnWidths",
        "morrow:configGetMailHiddenColumns" => "mailHiddenColumns",
        "morrow:configGetOnboarding" => "onboarding",
        "morrow:configGetChangelogSeen" => "changelogSeen",
        "emailBrain:getComposeSettings" => "brainCompose",
        _ => return None,
    })
}

pub fn setting_set_key(channel: &str) -> Option<&'static str> {
    Some(match channel {
        "config:setTheme" => "theme",
        "morrow:configSetAccent" => "accent",
        "morrow:configSetTimeFormat" => "timeFormat",
        "morrow:configSetDateFormat" => "dateFormat",
        "morrow:configSetTranslateTargetLanguage" => "translateTargetLanguage",
        "morrow:configSetConversationViewEnabled" => "conversationView",
        "morrow:configSetAutoLoadRemoteImages" => "remoteImages",
        "morrow:configSetUndoSendDelaySeconds" => "undoSendDelaySeconds",
        "morrow:configSetSnoozeEffective" => "snooze",
        "morrow:configSetAiWriteAutoOpenOnReply" => "aiWriteAutoOpenOnReply",
        "morrow:configSetShowFolderChips" => "showFolderChips",
        "morrow:configSetSidebarGmailFoldersExpanded" => "sidebarGmailFoldersExpanded",
        "morrow:configSetSidebarOutlookFoldersExpanded" => "sidebarOutlookFoldersExpanded",
        "morrow:configSetMarkReadCompletesAgentTodos" => "markReadCompletesAgentTodos",
        "morrow:configSetSidebarCollapsedFolders" => "sidebarCollapsedFolders",
        "morrow:configSetSidebarAccountFoldersExpanded" => "sidebarAccountFoldersExpanded",
        "morrow:configSetComposeQuoteWidth" => "composeQuoteWidth",
        "morrow:configSetBrainRefreshCadence" => "brainRefreshCadence",
        "morrow:configSetSyncHorizonDays" => "syncHorizonDays",
        "morrow:configSetCompactMessageList" => "compactMessageList",
        "morrow:configSetMailNotificationsEnabled" => "mailNotificationsEnabled",
        "morrow:configSetMailNotificationPreview" => "mailNotificationPreview",
        "morrow:configSetDefaultScheduleDelayMinutes" => "defaultScheduleDelayMinutes",
        "morrow:configSetLayoutPanes" => "layoutPanes",
        "morrow:configSetMailView" => "mailView",
        "morrow:configSetMailColumnOrder" => "mailColumnOrder",
        "morrow:configSetMailColumnWidths" => "mailColumnWidths",
        "morrow:configSetMailHiddenColumns" => "mailHiddenColumns",
        "morrow:configSetOnboarding" => "onboarding",
        "morrow:configSetChangelogSeen" => "changelogSeen",
        "emailBrain:saveComposeSettings" => "brainCompose",
        _ => return None,
    })
}

pub fn classify_invoke(channel: InvokeChannel) -> DomainPolicy {
    use InvokeChannel::*;
    if let Some(key) = setting_get_key(channel.as_str()) {
        return DomainPolicy::SettingGet(key);
    }
    if let Some(key) = setting_set_key(channel.as_str()) {
        return DomainPolicy::SettingSet(key);
    }
    match channel {
        AppGetVersion
        | HostUpdateGetState
        | MailGetNotificationSettings
        | MailListImapSmtpPresets
        | MailLocalFolders
        | MailGetSyncStatus
        | MailGetBodySyncStatus
        | MailTakeNotificationTarget
        | MailListScheduled => DomainPolicy::CredentialFreeBoot,

        MailListAccounts
        | MailListFromCache
        | MailSearchLocal
        | MailSearch
        | MailOpenEmail
        | MailReadCachedBody
        | MailListThreadMessages
        | MailSearchSender
        | MailSuggestRecipients
        | MailListSnoozed
        | MailListTemplates
        | MailPreviewAttachmentData => DomainPolicy::CredentialFreeMailRead,

        BotGetAccess => DomainPolicy::CredentialFreeBotRead,

        MailPrepareSummary
        | MailSummarizeEmail
        | MailCancelSummary
        | MailTranslateStart
        | MailTranslateCancel
        | AiDraftWriteStart
        | AiDraftWriteCancel
        | ComposeTranslateSelection => DomainPolicy::CredentialFreeAssist,

        ReaderCopyLocalMessageLink
        | ReaderClearLocalMessageLink
        | ReaderPrivateChecklist
        | MailListCopyAsTable
        | ComposeOpen
        | ComposePullSeed
        | ComposeSetTitle
        | ReaderOpen
        | ReaderPullSeed
        | ReaderArrangePair
        | TranslateOpen
        | TranslatePullSeed
        | TranslateReport => DomainPolicy::LocalMessageAndWindow,

        MailMboxPick
        | MailEmlPick
        | MailMboxJobs
        | MailMboxStatus
        | MailMboxStart
        | MailMboxCancel
        | MailMboxDiscard
        | MailManageLocalFolder
        | MailTransferToLocal
        | MailMoveLocalMessage
        | MailExportLocalMessage
        | MailExportLocalMbox
        | MailReviewForwardOriginals
        | MailStageForwardOriginals
        | MailGetComposeContext
        | MailGetIncompleteBodyTarget
        | HostGetDebugLog
        | MailSentFollowups
        | MailPrepareDraft
        | MailPrepareForward
        | MailDsnRedraft
        | MailDownloadAttachment
        | MailRevealSavedAttachment
        | MailDownloadAttachmentsZip
        | MailAttachmentSaveList
        | MailFetchAttachmentBytes
        | MailPreviewAttachedMessage
        | MailCancelAttachmentRequest
        | MailUploadAttachment
        | MailOpenAttachmentExternally
        | MailUpsertDraft
        | MailReadDraftWording
        | MailScheduleSend
        | MailCancelScheduled
        | MailRestoreScheduled
        | MailEditScheduled
        | MailSaveTemplate
        | MailDeleteTemplate
        | MailListSignatures
        | MailUpsertSignature
        | MailDeleteSignature
        | ReceiptPdfBytes
        | ReceiptPdfReady
        | ReceiptPdfSave
        | ReceiptPdfCancel => DomainPolicy::DeferredLocalBatch2,

        _ => DomainPolicy::CredentialOrProviderWrite,
    }
}

pub fn is_credential_free_channel(channel: &str) -> bool {
    InvokeChannel::try_from(channel)
        .map(classify_invoke)
        .is_ok_and(DomainPolicy::is_credential_free_admitted)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListTemplatesRequest<'a> {
    pub account_id: &'a str,
}

pub fn parse_list_templates_request(
    payload: &Value,
) -> Result<ListTemplatesRequest<'_>, ErrorEnvelope> {
    let account_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.encode_utf16().count() <= 256)
        .ok_or_else(|| {
            error_envelope(
                "template_mailbox",
                "Choose a connected mailbox for templates.",
            )
        })?;
    Ok(ListTemplatesRequest { account_id })
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewAttachmentRequest<'a> {
    pub account_id: &'a str,
    pub email_id: &'a str,
    pub message_id: Option<&'a str>,
    pub attachment_id: &'a str,
    pub filename: Option<&'a str>,
    #[serde(rename = "requestId")]
    pub request_id: Option<&'a str>,
}

pub fn parse_preview_attachment_request<'a>(
    seed: Option<&Value>,
    payload: &'a Value,
) -> Result<PreviewAttachmentRequest<'a>, ErrorEnvelope> {
    let query = PreviewAttachmentRequest::deserialize(payload)
        .map_err(|_| error_envelope("invalid", "Select a ZIP attachment in the message reader."))?;
    if query.account_id.is_empty()
        || query.email_id.is_empty()
        || query.attachment_id.is_empty()
        || query.message_id.is_some_and(|id| id != query.email_id)
        || seed
            .is_some_and(|s| s["accountId"] != query.account_id || s["messageId"] != query.email_id)
    {
        return Err(error_envelope(
            "not-found",
            "That attachment is no longer available.",
        ));
    }
    Ok(query)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotAccountEntry {
    pub account_id: String,
    pub email: String,
    pub display_name: String,
}

pub fn bot_get_access_snapshot(accounts: Vec<BotAccountEntry>) -> Value {
    json!({
        "available": false,
        "enabled": false,
        "bindHost": "127.0.0.1",
        "port": 47831,
        "listen": { "listening": false, "host": "127.0.0.1", "port": 47831 },
        "accounts": accounts,
        "grants": [],
        "drafts": [],
        "draftsAvailable": false,
        "sends": [],
        "mailActions": [],
        "mailActionsAvailable": false,
        "audit": [],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converges_drifted_channels_and_blocks_credentialed_channels() {
        for ch in [
            "mail:listTemplates",
            "mail:previewAttachmentData",
            "bot:getAccess",
            "mail-list:copyAsTable",
            "reader:privateChecklist",
        ] {
            assert!(is_credential_free_channel(ch), "expected {ch} admitted");
        }
        for closed in [
            "mail:connectImapSmtp",
            "mail:oauthStatus",
            "mail:send",
            "mail:delete",
            "host:aiTest",
            "bot:mintGrant",
        ] {
            assert!(
                !is_credential_free_channel(closed),
                "expected {closed} closed"
            );
        }

        assert_eq!(
            parse_list_templates_request(&json!({}))
                .unwrap_err()
                .error
                .code,
            "template_mailbox"
        );
        assert_eq!(
            parse_preview_attachment_request(
                None,
                &json!({ "accountId": "a1", "emailId": "m1", "attachmentId": "att1", "extra": 1 })
            )
            .unwrap_err()
            .error
            .code,
            "invalid"
        );
        assert_eq!(
            parse_preview_attachment_request(
                Some(&json!({ "accountId": "a1", "messageId": "m2" })),
                &json!({ "accountId": "a1", "emailId": "m1", "attachmentId": "att1" })
            )
            .unwrap_err()
            .error
            .code,
            "not-found"
        );
        let snap = bot_get_access_snapshot(vec![BotAccountEntry {
            account_id: "syn-1".into(),
            email: "syn@example.invalid".into(),
            display_name: "Syn".into(),
        }]);
        assert_eq!(snap["enabled"], false);
        assert_eq!(snap["bindHost"], "127.0.0.1");
        assert_eq!(snap["port"], 47831);
        assert_eq!(snap["accounts"][0]["accountId"], "syn-1");
    }
}
