use crate::{Request, UnsupportedChannel};
use Request::{Invoke, Send};

macro_rules! channels {
    ($name:ident { $($variant:ident => $wire:literal,)* }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($variant,)*
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)*
                }
            }
        }

        impl TryFrom<&str> for $name {
            type Error = UnsupportedChannel;

            fn try_from(wire: &str) -> Result<Self, Self::Error> {
                match wire {
                    $($wire => Ok(Self::$variant),)*
                    _ => Err(UnsupportedChannel),
                }
            }
        }
    };
}

// List generic invokes and helper-only invokes separately. Shared helper
// channels reference the same enum variants as the generic renderer.
macro_rules! invokes {
    (generic { $($generic:ident => $wire:literal,)* }
     helper_only { $($helper:ident => $other:literal,)* }) => {
        channels!(InvokeChannel {
            $($generic => $wire,)*
            $($helper => $other,)*
        });

        impl InvokeChannel {
            pub const GENERIC: &'static [Self] = &[$(Self::$generic,)*];
        }
    };
}

invokes! {
    generic {
        TimelineCheck => "timeline:check",
        TimelineSearch => "timeline:search",
        TimelineSource => "timeline:source",
        TimelinePrepare => "timeline:prepare",
        TimelineDownload => "timeline:download",
        TimelineGenerate => "timeline:generate",
        TimelineCancel => "timeline:cancel",
        TimelineList => "timeline:list",
        TimelineGet => "timeline:get",
        TimelineDelete => "timeline:delete",
        TimelineExport => "timeline:export",
        AppGetVersion => "app:getVersion",
        HostUpdateGetState => "host:updateGetState",
        HostUpdateCheck => "host:updateCheck",
        HostUpdateInstall => "host:updateInstall",
        HostUpdateManual => "host:updateManual",
        ConfigGetTheme => "config:getTheme",
        ConfigSetTheme => "config:setTheme",
        MorrowConfigGetAccent => "morrow:configGetAccent",
        MorrowConfigSetAccent => "morrow:configSetAccent",
        MorrowConfigGetTimeFormat => "morrow:configGetTimeFormat",
        MorrowConfigSetTimeFormat => "morrow:configSetTimeFormat",
        MorrowConfigGetDateFormat => "morrow:configGetDateFormat",
        MorrowConfigSetDateFormat => "morrow:configSetDateFormat",
        MorrowConfigGetTranslateTargetLanguage => "morrow:configGetTranslateTargetLanguage",
        MorrowConfigSetTranslateTargetLanguage => "morrow:configSetTranslateTargetLanguage",
        MorrowConfigGetConversationViewEnabled => "morrow:configGetConversationViewEnabled",
        MorrowConfigSetConversationViewEnabled => "morrow:configSetConversationViewEnabled",
        MorrowConfigGetAutoLoadRemoteImages => "morrow:configGetAutoLoadRemoteImages",
        MorrowConfigSetAutoLoadRemoteImages => "morrow:configSetAutoLoadRemoteImages",
        MorrowConfigGetUndoSendDelaySeconds => "morrow:configGetUndoSendDelaySeconds",
        MorrowConfigSetUndoSendDelaySeconds => "morrow:configSetUndoSendDelaySeconds",
        MorrowConfigGetSnoozeEffective => "morrow:configGetSnoozeEffective",
        MorrowConfigSetSnoozeEffective => "morrow:configSetSnoozeEffective",
        MorrowConfigGetAiWriteAutoOpenOnReply => "morrow:configGetAiWriteAutoOpenOnReply",
        MorrowConfigSetAiWriteAutoOpenOnReply => "morrow:configSetAiWriteAutoOpenOnReply",
        MorrowConfigGetShowFolderChips => "morrow:configGetShowFolderChips",
        MorrowConfigSetShowFolderChips => "morrow:configSetShowFolderChips",
        MorrowConfigGetSidebarGmailFoldersExpanded => "morrow:configGetSidebarGmailFoldersExpanded",
        MorrowConfigSetSidebarGmailFoldersExpanded => "morrow:configSetSidebarGmailFoldersExpanded",
        MorrowConfigGetSidebarOutlookFoldersExpanded => "morrow:configGetSidebarOutlookFoldersExpanded",
        MorrowConfigSetSidebarOutlookFoldersExpanded => "morrow:configSetSidebarOutlookFoldersExpanded",
        MorrowConfigGetMarkReadCompletesAgentTodos => "morrow:configGetMarkReadCompletesAgentTodos",
        MorrowConfigSetMarkReadCompletesAgentTodos => "morrow:configSetMarkReadCompletesAgentTodos",
        MorrowConfigGetSidebarCollapsedFolders => "morrow:configGetSidebarCollapsedFolders",
        MorrowConfigSetSidebarCollapsedFolders => "morrow:configSetSidebarCollapsedFolders",
        MorrowConfigGetSidebarAccountFoldersExpanded => "morrow:configGetSidebarAccountFoldersExpanded",
        MorrowConfigSetSidebarAccountFoldersExpanded => "morrow:configSetSidebarAccountFoldersExpanded",
        MorrowConfigGetComposeQuoteWidth => "morrow:configGetComposeQuoteWidth",
        MorrowConfigSetComposeQuoteWidth => "morrow:configSetComposeQuoteWidth",
        MorrowConfigGetBrainRefreshCadence => "morrow:configGetBrainRefreshCadence",
        MorrowConfigSetBrainRefreshCadence => "morrow:configSetBrainRefreshCadence",
        MorrowConfigGetSyncHorizonDays => "morrow:configGetSyncHorizonDays",
        MorrowConfigSetSyncHorizonDays => "morrow:configSetSyncHorizonDays",
        MorrowConfigGetCompactMessageList => "morrow:configGetCompactMessageList",
        MorrowConfigSetCompactMessageList => "morrow:configSetCompactMessageList",
        MorrowConfigGetMailNotificationsEnabled => "morrow:configGetMailNotificationsEnabled",
        MorrowConfigSetMailNotificationsEnabled => "morrow:configSetMailNotificationsEnabled",
        MorrowConfigGetMailNotificationPreview => "morrow:configGetMailNotificationPreview",
        MorrowConfigSetMailNotificationPreview => "morrow:configSetMailNotificationPreview",
        MailGetNotificationSettings => "mail:getNotificationSettings",
        MailTakeNotificationTarget => "mail:takeNotificationTarget",
        MorrowConfigGetDefaultScheduleDelayMinutes => "morrow:configGetDefaultScheduleDelayMinutes",
        MorrowConfigSetDefaultScheduleDelayMinutes => "morrow:configSetDefaultScheduleDelayMinutes",
        MorrowConfigGetLayoutPanes => "morrow:configGetLayoutPanes",
        MorrowConfigSetLayoutPanes => "morrow:configSetLayoutPanes",
        MorrowConfigGetMailView => "morrow:configGetMailView",
        MorrowConfigSetMailView => "morrow:configSetMailView",
        MorrowConfigGetMailColumnOrder => "morrow:configGetMailColumnOrder",
        MorrowConfigSetMailColumnOrder => "morrow:configSetMailColumnOrder",
        MorrowConfigGetMailColumnWidths => "morrow:configGetMailColumnWidths",
        MorrowConfigSetMailColumnWidths => "morrow:configSetMailColumnWidths",
        MorrowConfigGetMailHiddenColumns => "morrow:configGetMailHiddenColumns",
        MorrowConfigSetMailHiddenColumns => "morrow:configSetMailHiddenColumns",
        MorrowConfigGetOnboarding => "morrow:configGetOnboarding",
        MorrowConfigSetOnboarding => "morrow:configSetOnboarding",
        MorrowConfigGetChangelogSeen => "morrow:configGetChangelogSeen",
        MorrowConfigSetChangelogSeen => "morrow:configSetChangelogSeen",
        HostAiGetConfig => "host:aiGetConfig",
        HostChatgptStatus => "host:chatgptStatus",
        HostChatgptStart => "host:chatgptStart",
        HostChatgptCallback => "host:chatgptCallback",
        HostChatgptCancel => "host:chatgptCancel",
        HostChatgptSignOut => "host:chatgptSignOut",
        HostChatgptSelect => "host:chatgptSelect",
        HostChatgptPreferences => "host:chatgptPreferences",
        HostChatgptResumeUsage => "host:chatgptResumeUsage",
        HostAiSaveConfig => "host:aiSaveConfig",
        HostAiTest => "host:aiTest",
        HostAiListModels => "host:aiListModels",
        HostAiConsentStatus => "host:aiConsentStatus",
        HostAiConsentGrant => "host:aiConsentGrant",
        HostAiConsentRevoke => "host:aiConsentRevoke",
        ComposeTranslateSelection => "compose:translateSelection",
        MailListAccounts => "mail:listAccounts",
        MailLocalFolders => "mail:localFolders",
        MailMboxPick => "mail:mboxPick",
        MailEmlPick => "mail:emlPick",
        MailMboxJobs => "mail:mboxJobs",
        MailMboxStatus => "mail:mboxStatus",
        MailMboxStart => "mail:mboxStart",
        MailMboxCancel => "mail:mboxCancel",
        MailMboxDiscard => "mail:mboxDiscard",
        MailManageLocalFolder => "mail:manageLocalFolder",
        MailTransferToLocal => "mail:transferToLocal",
        MailCrossMailboxCopy => "mail:crossMailboxCopy",
        MailCrossMailboxMove => "mail:crossMailboxMove",
        MailMoveLocalMessage => "mail:moveLocalMessage",
        MailExportLocalMessage => "mail:exportLocalMessage",
        MailExportLocalMbox => "mail:exportLocalMbox",
        MailReviewForwardOriginals => "mail:reviewForwardOriginals",
        MailStageForwardOriginals => "mail:stageForwardOriginals",
        MailGetComposeContext => "mail:getComposeContext",
        EmailBrainGetComposeSettings => "emailBrain:getComposeSettings",
        EmailBrainSaveComposeSettings => "emailBrain:saveComposeSettings",
        MailListImapSmtpPresets => "mail:listImapSmtpPresets",
        MailDiscoverMail => "mail:discoverMail",
        MailConnectImapSmtp => "mail:connectImapSmtp",
        MailAddAccount => "mail:addAccount",
        MailMigrateGmail => "mail:migrateGmail",
        MailCancelOauth => "mail:cancelOAuth",
        MailOauthStatus => "mail:oauthStatus",
        MailGoogleOauthStatus => "mail:googleOauthStatus",
        MailImportGoogleOauth => "mail:importGoogleOauth",
        MailClearGoogleOauth => "mail:clearGoogleOauth",
        MailGrantOrganize => "mail:grantOrganize",
        MailGrantVacation => "mail:grantVacation",
        MailVacationGet => "mail:vacationGet",
        MailVacationPut => "mail:vacationPut",
        MailListProviderFolders => "mail:listProviderFolders",
        MailFolderManagement => "mail:folderManagement",
        MailCreateProviderFolder => "mail:createProviderFolder",
        MailRenameProviderFolder => "mail:renameProviderFolder",
        MailDeleteProviderFolder => "mail:deleteProviderFolder",
        MailMoveProviderFolder => "mail:moveProviderFolder",
        MailMoveFolder => "mail:moveFolder",
        MailModifyMessageLabels => "mail:modifyMessageLabels",
        MailMoveProviderMessage => "mail:moveProviderMessage",
        MailListInboxRules => "mail:listInboxRules",
        MailSaveInboxRule => "mail:saveInboxRule",
        MailDeleteInboxRule => "mail:deleteInboxRule",
        MailGrantRules => "mail:grantRules",
        MailRemoveAccount => "mail:removeAccount",
        MailSetAccountLabel => "mail:setAccountLabel",
        MailSetOnline => "mail:setOnline",
        CalendarStatus => "calendar:status",
        CalendarConnect => "calendar:connect",
        CalendarList => "calendar:list",
        CalendarCreateEvent => "calendar:createEvent",
        CalendarUpdateEvent => "calendar:updateEvent",
        CalendarDeleteEvent => "calendar:deleteEvent",
        MailListFromCache => "mail:listFromCache",
        MailGetSyncStatus => "mail:getSyncStatus",
        MailGetBodySyncStatus => "mail:getBodySyncStatus",
        MailGetIncompleteBodyTarget => "mail:getIncompleteBodyTarget",
        MailListFromNetwork => "mail:listFromNetwork",
        HostGetDebugLog => "host:getDebugLog",
        MailOpenEmail => "mail:openEmail",
        MailUnsubscribe => "mail:unsubscribe",
        MailReadCachedBody => "mail:readCachedBody",
        MailSentFollowups => "mail:sentFollowups",
        MailPrepareDraft => "mail:prepareDraft",
        MailPrepareForward => "mail:prepareForward",
        MailDsnRedraft => "mail:dsnRedraft",
        MailMarkRead => "mail:markRead",
        MailMarkReadBatch => "mail:markReadBatch",
        MailToggleStar => "mail:toggleStar",
        MailToggleStarBatch => "mail:toggleStarBatch",
        MailSearch => "mail:search",
        MailSearchLocal => "mail:searchLocal",
        MailSearchSender => "mail:searchSender",
        MailSuggestRecipients => "mail:suggestRecipients",
        MailListThreadMessages => "mail:listThreadMessages",
        MailDownloadAttachment => "mail:downloadAttachment",
        MailRevealSavedAttachment => "mail:revealSavedAttachment",
        MailDownloadAttachmentsZip => "mail:downloadAttachmentsZip",
        MailAttachmentSaveList => "mail:attachmentSaveList",
        MailFetchAttachmentBytes => "mail:fetchAttachmentBytes",
        MailPreviewAttachedMessage => "mail:previewAttachedMessage",
        MailPreviewAttachmentData => "mail:previewAttachmentData",
        MailCancelAttachmentRequest => "mail:cancelAttachmentRequest",
        MailUploadAttachment => "mail:uploadAttachment",
        MailOpenAttachmentExternally => "mail:openAttachmentExternally",
        MailArchive => "mail:archive",
        MailArchiveBatch => "mail:archiveBatch",
        MailThreadArchive => "mail:threadArchive",
        MailDelete => "mail:delete",
        MailDeleteBatch => "mail:deleteBatch",
        MailThreadTrash => "mail:threadTrash",
        MailMoveToFolder => "mail:moveToFolder",
        MailUndoRemoval => "mail:undoRemoval",
        MailSnoozeThread => "mail:snoozeThread",
        MailUnsnoozeThread => "mail:unsnoozeThread",
        MailListSnoozed => "mail:listSnoozed",
        MailUpsertDraft => "mail:upsertDraft",
        MailReadDraftWording => "mail:readDraftWording",
        MailSend => "mail:send",
        MailScheduleSend => "mail:scheduleSend",
        MailListScheduled => "mail:listScheduled",
        MailCancelScheduled => "mail:cancelScheduled",
        MailRestoreScheduled => "mail:restoreScheduled",
        MailEditScheduled => "mail:editScheduled",
        MailListTemplates => "mail:listTemplates",
        MailSaveTemplate => "mail:saveTemplate",
        MailDeleteTemplate => "mail:deleteTemplate",
        MailListSignatures => "mail:listSignatures",
        MailUpsertSignature => "mail:upsertSignature",
        MailDeleteSignature => "mail:deleteSignature",
        MailTranslateStart => "mail:translateStart",
        MailTranslateCancel => "mail:translateCancel",
        MailPrepareSummary => "mail:prepareSummary",
        MailSummarizeEmail => "mail:summarizeEmail",
        MailCancelSummary => "mail:cancelSummary",
        AiDraftWriteStart => "aiDraftWrite:start",
        AiDraftWriteCancel => "aiDraftWrite:cancel",
        AiDraftWriteReplySuggestions => "aiDraftWrite:replySuggestions",
        EmailBrainGetCached => "emailBrain:getCached",
        EmailBrainGetRefreshStatus => "emailBrain:getRefreshStatus",
        EmailBrainRefresh => "emailBrain:refresh",
        EmailBrainRebuild => "emailBrain:rebuild",
        EmailBrainAddWritingRule => "emailBrain:addWritingRule",
        EmailBrainSetWritingRule => "emailBrain:setWritingRule",
        EmailBrainDeleteWritingRule => "emailBrain:deleteWritingRule",
        EmailBrainGetCategories => "emailBrain:getCategories",
        EmailBrainSaveCategories => "emailBrain:saveCategories",
        EmailBrainAddCategoryViaPrompt => "emailBrain:addCategoryViaPrompt",
        EmailBrainFixCategory => "emailBrain:fixCategory",
        EmailBrainFixItem => "emailBrain:fixItem",
        EmailBrainForgetItem => "emailBrain:forgetItem",
        EmailBrainGetSkills => "emailBrain:getSkills",
        EmailBrainGetLibrarySkills => "emailBrain:getLibrarySkills",
        EmailBrainInstallSkill => "emailBrain:installSkill",
        EmailBrainRemoveSkill => "emailBrain:removeSkill",
        EmailBrainSaveCustomSkill => "emailBrain:saveCustomSkill",
        EmailBrainDeleteCustomSkill => "emailBrain:deleteCustomSkill",
        EmailBrainRunSkill => "emailBrain:runSkill",
        EmailBrainSetSkillSchedule => "emailBrain:setSkillSchedule",
        EmailBrainDeleteSkillSchedule => "emailBrain:deleteSkillSchedule",
        EmailBrainConfirmProposal => "emailBrain:confirmProposal",
        EmailBrainDismissProposal => "emailBrain:dismissProposal",
        NativeAgentHome => "nativeAgent:home",
        NativeAgentHomeSkills => "nativeAgent:home:skills",
        NativeAgentHomeLibrarySkills => "nativeAgent:home:librarySkills",
        NativeAgentHomeTodosCached => "nativeAgent:home:todosCached",
        NativeAgentHomeRefreshTaxonomy => "nativeAgent:home:refreshTaxonomy",
        NativeAgentHomeTodoUpdate => "nativeAgent:home:todoUpdate",
        NativeAgentHomeReplyTarget => "nativeAgent:home:replyTarget",
        NativeAgentLearningList => "nativeAgent:learning:list",
        NativeAgentLearningForget => "nativeAgent:learning:forget",
        NativeAgentLearningObserve => "nativeAgent:learning:observe",
        NativeAgentLearningMoveCategory => "nativeAgent:learning:moveCategory",
        NativeAgentGetTriage => "nativeAgent:getTriage",
        NativeAgentTriage => "nativeAgent:triage",
        NativeAgentHistory => "nativeAgent:history",
        NativeAgentChat => "nativeAgent:chat",
        NativeAgentChatHistory => "nativeAgent:chatHistory",
        NativeAgentChatShow => "nativeAgent:chatShow",
        NativeAgentMemoryGet => "nativeAgent:memoryGet",
        NativeAgentMemorySet => "nativeAgent:memorySet",
        BotGetAccess => "bot:getAccess",
        BotSetupText => "bot:setupText",
        BotSetEnabled => "bot:setEnabled",
        BotSetServeHost => "bot:setServeHost",
        BotMintGrant => "bot:mintGrant",
        BotConfigureProactive => "bot:configureProactive",
        BotRotateGrant => "bot:rotateGrant",
        BotRevokeGrant => "bot:revokeGrant",
        BotDeleteGrant => "bot:deleteGrant",
        BotProbeServe => "bot:probeServe",
        BotDraftComposeSeed => "bot:draftComposeSeed",
        BotDismissDraftProposal => "bot:dismissDraftProposal",
        ComposeOpen => "compose:open",
        ComposePullSeed => "compose:pullSeed",
        ComposeSetTitle => "compose:setTitle",
        ReaderOpen => "reader:open",
        ReaderPullSeed => "reader:pullSeed",
        ReaderCopyLocalMessageLink => "reader:copyLocalMessageLink",
        MailListCopyAsTable => "mail-list:copyAsTable",
        ReaderPrivateChecklist => "reader:privateChecklist",
        ReaderClearLocalMessageLink => "reader:clearLocalMessageLink",
        TranslateOpen => "translate:open",
        TranslatePullSeed => "translate:pullSeed",
        TranslateReport => "translate:report",
    }
    helper_only {
        ReaderArrangePair => "reader:arrangePair",
        ReceiptPdfBytes => "receipt-pdf:bytes",
        ReceiptPdfReady => "receipt-pdf:ready",
        ReceiptPdfSave => "receipt-pdf:save",
        ReceiptPdfCancel => "receipt-pdf:cancel",
    }
}

channels!(EventChannel {
    TimelineProgress => "timeline:progress",
    HostUpdatePrepareForInstall => "host:updatePrepareForInstall",
    HostUpdateResume => "host:updateResume",
    HostUpdateState => "host:updateState",
    MailAccountsUpdated => "mail:accountsUpdated",
    MailLocalFoldersUpdated => "mail:localFoldersUpdated",
    MailFolderManagementChanged => "mail:folderManagementChanged",
    MailEmailsUpdated => "mail:emailsUpdated",
    MailNotificationClicked => "mail:notificationClicked",
    MailBodyUpdated => "mail:bodyUpdated",
    MailAttachmentProgress => "mail:attachmentProgress",
    MailActionsSettled => "mail:actionsSettled",
    MailSyncStatus => "mail:syncStatus",
    MailBodySyncStatus => "mail:bodySyncStatus",
    MailTranslateEvent => "mail:translate:event",
    TranslateUpdate => "translate:update",
    AiDraftWriteEvent => "aiDraftWrite:event",
    EmailBrainUpdated => "emailBrain:updated",
    EmailBrainRefreshState => "emailBrain:refreshState",
    EmailBrainRebuildState => "emailBrain:rebuildState",
    EmailBrainScheduleFired => "emailBrain:scheduleFired",
    NativeAgentHomeUpdated => "nativeAgent:homeUpdated",
    HostMenuAction => "host:menuAction",
    AppConfirmQuitScheduled => "app:confirmQuitScheduled",
    AppDismissQuitScheduled => "app:dismissQuitScheduled",
    ComposeRequestClose => "compose:requestClose",
    ReaderOpenFailed => "reader:openFailed",
});

channels!(SendChannel {
    HostUpdateStartupReady => "host:updateStartupReady",
    HostUpdatePrepared => "host:updatePrepared",
    AppQuitScheduledShown => "app:quitScheduledShown",
    AppQuitScheduledChoice => "app:quitScheduledChoice",
    ComposeAllowClose => "compose:allowClose",
});

pub(crate) const RENDERER_METHODS: &[(&str, Request)] = &[
    (
        "reportUpdateReady",
        Send(SendChannel::HostUpdateStartupReady),
    ),
    (
        "replyUpdatePreparation",
        Send(SendChannel::HostUpdatePrepared),
    ),
    (
        "replyQuitScheduledShown",
        Send(SendChannel::AppQuitScheduledShown),
    ),
    (
        "replyQuitScheduled",
        Send(SendChannel::AppQuitScheduledChoice),
    ),
    ("openComposeWindow", Invoke(InvokeChannel::ComposeOpen)),
    ("pullComposeSeed", Invoke(InvokeChannel::ComposePullSeed)),
    ("allowComposeClose", Send(SendChannel::ComposeAllowClose)),
    ("setComposeTitle", Invoke(InvokeChannel::ComposeSetTitle)),
    ("openReaderWindow", Invoke(InvokeChannel::ReaderOpen)),
    ("openEmailForReader", Invoke(InvokeChannel::MailOpenEmail)),
    ("pullReaderSeed", Invoke(InvokeChannel::ReaderPullSeed)),
    (
        "arrangeReaderPair",
        Invoke(InvokeChannel::ReaderArrangePair),
    ),
    ("openTranslateWindow", Invoke(InvokeChannel::TranslateOpen)),
    (
        "pullTranslateSeed",
        Invoke(InvokeChannel::TranslatePullSeed),
    ),
    ("reportTranslate", Invoke(InvokeChannel::TranslateReport)),
];

pub(crate) const AI_SETUP_METHODS: &[(&str, Request)] = &[
    ("get", Invoke(InvokeChannel::HostAiGetConfig)),
    ("save", Invoke(InvokeChannel::HostAiSaveConfig)),
    ("test", Invoke(InvokeChannel::HostAiTest)),
    ("listModels", Invoke(InvokeChannel::HostAiListModels)),
    ("consentStatus", Invoke(InvokeChannel::HostAiConsentStatus)),
    ("consentGrant", Invoke(InvokeChannel::HostAiConsentGrant)),
    ("consentRevoke", Invoke(InvokeChannel::HostAiConsentRevoke)),
    ("chatgptStatus", Invoke(InvokeChannel::HostChatgptStatus)),
    ("chatgptStart", Invoke(InvokeChannel::HostChatgptStart)),
    (
        "chatgptCallback",
        Invoke(InvokeChannel::HostChatgptCallback),
    ),
    ("chatgptCancel", Invoke(InvokeChannel::HostChatgptCancel)),
    ("chatgptSignOut", Invoke(InvokeChannel::HostChatgptSignOut)),
    ("chatgptSelect", Invoke(InvokeChannel::HostChatgptSelect)),
    (
        "chatgptPreferences",
        Invoke(InvokeChannel::HostChatgptPreferences),
    ),
    (
        "chatgptResumeUsage",
        Invoke(InvokeChannel::HostChatgptResumeUsage),
    ),
];

pub(crate) const RECEIPT_PDF_METHODS: &[(&str, Request)] = &[
    ("bytes", Invoke(InvokeChannel::ReceiptPdfBytes)),
    ("ready", Invoke(InvokeChannel::ReceiptPdfReady)),
    ("save", Invoke(InvokeChannel::ReceiptPdfSave)),
    ("cancel", Invoke(InvokeChannel::ReceiptPdfCancel)),
];

/// Native desktop host channels intercepted directly by platform shells (macOS / Windows)
/// outside the Electron `renderer/preload.js` inventory.
#[allow(dead_code)]
pub(crate) const READER_OPEN_EXTERNAL_LINK: &str = "reader:openExternalLink";
#[allow(dead_code)]
pub(crate) const HOST_CLOSE_SECONDARY_WINDOW: &str = "host:closeSecondaryWindow";
#[allow(dead_code)]
pub(crate) const NATIVE_HOST_INVOKE_CHANNELS: &[&str] = &[
    READER_OPEN_EXTERNAL_LINK,
    HOST_CLOSE_SECONDARY_WINDOW,
];

#[allow(dead_code)]
pub(crate) fn is_native_host_invoke(channel: &str) -> bool {
    NATIVE_HOST_INVOKE_CHANNELS.contains(&channel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_native_host_invoke_channels() {
        assert!(is_native_host_invoke("reader:openExternalLink"));
        assert!(is_native_host_invoke("host:closeSecondaryWindow"));
        assert!(!is_native_host_invoke("reader:arrangePair"));
        assert!(!is_native_host_invoke("mail:openEmail"));
    }
}
