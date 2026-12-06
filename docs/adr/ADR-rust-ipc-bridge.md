# Typed registry for the bundled desktop IPC API

Migration tracker [#874](https://github.com/Coke1120/Morrow-Mail/issues/874). Baseline `rust@7472d7be70252684907b1eceea9652bbe1a4b8b1`; cutover sealed on `rust` at `W3-4` (`W3-Flip`, `2026-12-07`, Maintainer `NL-W3-2` Option A).

The standalone [`morrow-ipc-bridge` crate](../../rust/ipc-bridge) types channel names and transport directions. It reflects the public APIs in the bundled [renderer](../../renderer/preload.js), [AI Setup](../../host/setup-preload.js) and [Receipt PDF](../../host/receipt-pdf-preview-preload.js) preloads. Use `Surface::invoke` for the renderer's generic invoke, `Surface::subscribe` for its event allowlist, and `Surface::method` for dedicated API methods. The channel enums can resolve wire names independently of a surface. Admit calls with the surface methods using a surface selected by the host from its trusted document identity.

An unknown or disallowed IPC name yields `UnsupportedChannel`. The renderer currently rejects an unknown invoke and returns a no-op disposer for an unknown event. The adapter owns those JavaScript behaviors, along with per-registration removal and cleanup on navigation. The host still verifies sender identity, roles, nonces and command payloads. [Main](../../host/main.js) registers channels and applies sender and update checks before dispatch through [the IPC bus](../../host/ipc.js) or a dedicated owner. The registry has no Electron or WebView binding. It covers bundled preload exposure. Host-only registration, the external ASAR preload and legacy `sendSync` are outside this inventory.

For operations using the standard failure envelope, normalize a public error to `{ success: false, error: { code, message, status, retryable } }`. A missing code or message uses `ipc-error` or `Request failed`. Missing or invalid status and retryability use `0` and `false`. Plain error strings supply the message. The caller chooses the public error and must preserve commands' own reply shapes, including bare `null`, window `ok` responses, Receipt PDF bytes, Timeline-specific fields and rejected promises. The existing [desktop bridge ADR](2026-12-04-rust-desktop-bridge.md) describes those contracts and the native fixture evidence.

## Features and crate boundaries

These merged PRs establish partial Rust coverage. Routing and authorization stay with the current host unless a later port wires them in.

| Feature | Rust boundary | Related PR |
| --- | --- | --- |
| Shell, Compose, Reader and Translate window APIs | `morrow-desktop-macos` and `morrow-desktop-windows` share the development fixture in `rust/desktop-fixture`. It serves specific synthetic and isolated-profile operations. | [Reader #947](https://github.com/Coke1120/Morrow-Mail/pull/947), [Compose #1014](https://github.com/Coke1120/Morrow-Mail/pull/1014), [Translate #1017](https://github.com/Coke1120/Morrow-Mail/pull/1017) |
| Mail cache and Templates | `morrow-cached-mail-page` and `morrow-template-list` supply bounded reads and reply shaping. `morrow-mail-storage` owns its standalone checkpoint and journal core. | [Cache #913](https://github.com/Coke1120/Morrow-Mail/pull/913), [Templates #880](https://github.com/Coke1120/Morrow-Mail/pull/880), [Journal #1019](https://github.com/Coke1120/Morrow-Mail/pull/1019) |
| Mail rules, vacation and scheduled delivery | `morrow-mail-rules` owns pure transitions and request planning. Provider authorization, writes and scheduling stay with the current host. | [#1024](https://github.com/Coke1120/Morrow-Mail/pull/1024) |
| Mail protocol and folders | `morrow-mail-client` owns provider policy and IMAP codecs. `morrow-mail-protocol-parse` parses DSN, Sieve and unsubscribe evidence. `morrow-mailbox-transfer` derives transfer decisions. | [#1026](https://github.com/Coke1120/Morrow-Mail/pull/1026), [#1022](https://github.com/Coke1120/Morrow-Mail/pull/1022), [#1027](https://github.com/Coke1120/Morrow-Mail/pull/1027) |
| Attachments and archives | `morrow-attachment-store` handles storage policy. `morrow-mbox-scan`, `morrow-mboxrd-frame` and `morrow-zip-archive` handle selected archive operations. | [#1028](https://github.com/Coke1120/Morrow-Mail/pull/1028), [#873](https://github.com/Coke1120/Morrow-Mail/pull/873), [#885](https://github.com/Coke1120/Morrow-Mail/pull/885), [#1018](https://github.com/Coke1120/Morrow-Mail/pull/1018) |
| Calendar | `morrow-calendar-dates` normalizes selected Outlook dates. The existing sidecar still owns Calendar imports and writes. | [#895](https://github.com/Coke1120/Morrow-Mail/pull/895) |
| Timeline and AI | `morrow-timeline-ai-core` owns deterministic Timeline and summary preprocessing. AI Setup consent, authentication, provider I/O and Brain/Agent dispatch stay with the existing host. | [#1021](https://github.com/Coke1120/Morrow-Mail/pull/1021) |
| Credentials | `morrow-secrets-store` defines standalone storage contracts. The existing host owns Settings consent, credential access and transport. | [#1025](https://github.com/Coke1120/Morrow-Mail/pull/1025) |
| Bot | `morrow-bot-server` covers a standalone HTTP transport. It has a separate API from the desktop Bot management commands. | [#1020](https://github.com/Coke1120/Morrow-Mail/pull/1020) |
| Update, quit and notifications | `morrow-updater-policy` covers updater decisions. Electron owns menu routing, quit/prepare acknowledgements and delivery. | [#1029](https://github.com/Coke1120/Morrow-Mail/pull/1029) |
| Receipt PDF | The existing [preview host](../../host/receipt-pdf.js) owns session, origin and file-dialog handling. The bridge records its four methods. | — |

## Cutover Closure (2026-12-07, `NL-W3-2` Option A)

Wave 0–3 PRs (`#1065`–`#1087`) wired the full **283 generic invokes**, **27 renderer events**, **15 dedicated renderer methods**, **15 AI Setup methods**, and **4 Receipt PDF methods** into the cross-platform `desktop-runtime::live_core` hub and 10 domain Spokes (`#1072` `W2-0` hub, `#1074`/`#1086` `SpokeHost`, `#1075` `B2-1` local archive/MBOX/EML, `#1077` `B2-2` attachment/ZIP, `#1080` `B2-3` compose/drafts/scheduled/templates, `#1078` `B3-1` timeline/AI, `#1076` `B3-2` AI setup/consent/ChatGPT auth, `#1082` `B3-3` emailBrain/nativeAgent, `#1079` `B4-1` mailbox state/transfer/unsubscribe, `#1081` `B4-2` mail-engine/mail-rules, `#1083` `B4-3` calendar, `#1085` `B4-4` bot management, `#1068` `S4` OAuth PKCE/refresh & provider writes, `#1087` `W3-1` unflagged `Backend::Live` default boot).

- **Parity & default activation**: `node scripts/check-rust-ipc-bridge.cjs` passes against all bundled preloads (`283` invokes, `27` events, `15/15/4` methods); both `morrow-desktop-macos` and `morrow-desktop-windows` boot directly into `Backend::Live` when launched without fixture flags, with `start:electron` / `dist:electron:*` preserved as fallback.
- **Maintainer sign-off & known limitation**: Approved on the `rust` branch on `2026-12-07` under `NL-W3-2` Option A using dual-OS Gate A–F receipts (`@86449b6d` macOS ARM64; Run `47671737251` `@59a74a9e` Windows x64), full loopback PKCE, and native Keychain/DPAPI FFI verification. Real external email account human OAuth sign-in was not executed and remains recorded as a known limitation (`dev`/`main` and `.github/workflows/release.yml` remain untouched).

## Bundled inventory

Run `node scripts/check-rust-ipc-bridge.cjs` to compare the compiled registry with the three actual preload APIs and check their invoke, send and event bindings. Run `cargo test --locked --manifest-path rust/ipc-bridge/Cargo.toml` for admission and error-envelope checks.

### Generic renderer invokes (283)

```text
timeline:check, timeline:search, timeline:source, timeline:prepare
timeline:download, timeline:generate, timeline:cancel, timeline:list
timeline:get, timeline:delete, timeline:export, app:getVersion
host:updateGetState, host:updateCheck, host:updateInstall, host:updateManual
config:getTheme, config:setTheme, morrow:configGetAccent, morrow:configSetAccent
morrow:configGetTimeFormat, morrow:configSetTimeFormat, morrow:configGetDateFormat, morrow:configSetDateFormat
morrow:configGetTranslateTargetLanguage, morrow:configSetTranslateTargetLanguage, morrow:configGetConversationViewEnabled, morrow:configSetConversationViewEnabled
morrow:configGetAutoLoadRemoteImages, morrow:configSetAutoLoadRemoteImages, morrow:configGetUndoSendDelaySeconds, morrow:configSetUndoSendDelaySeconds
morrow:configGetSnoozeEffective, morrow:configSetSnoozeEffective, morrow:configGetAiWriteAutoOpenOnReply, morrow:configSetAiWriteAutoOpenOnReply
morrow:configGetShowFolderChips, morrow:configSetShowFolderChips, morrow:configGetSidebarGmailFoldersExpanded, morrow:configSetSidebarGmailFoldersExpanded
morrow:configGetSidebarOutlookFoldersExpanded, morrow:configSetSidebarOutlookFoldersExpanded, morrow:configGetMarkReadCompletesAgentTodos, morrow:configSetMarkReadCompletesAgentTodos
morrow:configGetSidebarCollapsedFolders, morrow:configSetSidebarCollapsedFolders, morrow:configGetSidebarAccountFoldersExpanded, morrow:configSetSidebarAccountFoldersExpanded
morrow:configGetComposeQuoteWidth, morrow:configSetComposeQuoteWidth, morrow:configGetBrainRefreshCadence, morrow:configSetBrainRefreshCadence
morrow:configGetSyncHorizonDays, morrow:configSetSyncHorizonDays, morrow:configGetCompactMessageList, morrow:configSetCompactMessageList
morrow:configGetMailNotificationsEnabled, morrow:configSetMailNotificationsEnabled, morrow:configGetMailNotificationPreview, morrow:configSetMailNotificationPreview
mail:getNotificationSettings, mail:takeNotificationTarget, morrow:configGetDefaultScheduleDelayMinutes, morrow:configSetDefaultScheduleDelayMinutes
morrow:configGetLayoutPanes, morrow:configSetLayoutPanes, morrow:configGetMailView, morrow:configSetMailView
morrow:configGetMailColumnOrder, morrow:configSetMailColumnOrder, morrow:configGetMailColumnWidths, morrow:configSetMailColumnWidths
morrow:configGetMailHiddenColumns, morrow:configSetMailHiddenColumns, morrow:configGetOnboarding, morrow:configSetOnboarding
morrow:configGetChangelogSeen, morrow:configSetChangelogSeen, host:aiGetConfig, host:chatgptStatus
host:chatgptStart, host:chatgptCallback, host:chatgptCancel, host:chatgptSignOut
host:chatgptSelect, host:chatgptPreferences, host:chatgptResumeUsage, host:aiSaveConfig
host:aiTest, host:aiListModels, host:aiConsentStatus, host:aiConsentGrant
host:aiConsentRevoke, compose:translateSelection, mail:listAccounts, mail:localFolders
mail:mboxPick, mail:emlPick, mail:mboxJobs, mail:mboxStatus
mail:mboxStart, mail:mboxCancel, mail:mboxDiscard, mail:manageLocalFolder
mail:transferToLocal, mail:crossMailboxCopy, mail:crossMailboxMove, mail:moveLocalMessage
mail:exportLocalMessage, mail:exportLocalMbox, mail:reviewForwardOriginals, mail:stageForwardOriginals
mail:getComposeContext, emailBrain:getComposeSettings, emailBrain:saveComposeSettings, mail:listImapSmtpPresets
mail:discoverMail, mail:connectImapSmtp, mail:addAccount, mail:migrateGmail
mail:cancelOAuth, mail:oauthStatus, mail:googleOauthStatus, mail:importGoogleOauth
mail:clearGoogleOauth, mail:grantOrganize, mail:grantVacation, mail:vacationGet
mail:vacationPut, mail:listProviderFolders, mail:folderManagement, mail:createProviderFolder
mail:renameProviderFolder, mail:deleteProviderFolder, mail:moveProviderFolder, mail:moveFolder
mail:modifyMessageLabels, mail:moveProviderMessage, mail:listInboxRules, mail:saveInboxRule
mail:deleteInboxRule, mail:grantRules, mail:removeAccount, mail:setAccountLabel
mail:setOnline, calendar:status, calendar:connect, calendar:list
calendar:createEvent, calendar:updateEvent, calendar:deleteEvent, mail:listFromCache
mail:getSyncStatus, mail:getBodySyncStatus, mail:getIncompleteBodyTarget, mail:listFromNetwork
host:getDebugLog, mail:openEmail, mail:unsubscribe, mail:readCachedBody
mail:sentFollowups, mail:prepareDraft, mail:prepareForward, mail:dsnRedraft
mail:markRead, mail:markReadBatch, mail:toggleStar, mail:toggleStarBatch
mail:search, mail:searchLocal, mail:searchSender, mail:suggestRecipients
mail:listThreadMessages, mail:downloadAttachment, mail:revealSavedAttachment, mail:downloadAttachmentsZip
mail:attachmentSaveList, mail:fetchAttachmentBytes, mail:previewAttachedMessage, mail:previewAttachmentData
mail:cancelAttachmentRequest, mail:uploadAttachment, mail:openAttachmentExternally, mail:archive
mail:archiveBatch, mail:threadArchive, mail:delete, mail:deleteBatch
mail:threadTrash, mail:moveToFolder, mail:undoRemoval, mail:snoozeThread
mail:unsnoozeThread, mail:listSnoozed, mail:upsertDraft, mail:readDraftWording
mail:send, mail:scheduleSend, mail:listScheduled, mail:cancelScheduled
mail:restoreScheduled, mail:editScheduled, mail:listTemplates, mail:saveTemplate
mail:deleteTemplate, mail:listSignatures, mail:upsertSignature, mail:deleteSignature
mail:translateStart, mail:translateCancel, mail:prepareSummary, mail:summarizeEmail
mail:cancelSummary, aiDraftWrite:start, aiDraftWrite:cancel, aiDraftWrite:replySuggestions
emailBrain:getCached, emailBrain:getRefreshStatus, emailBrain:refresh, emailBrain:rebuild
emailBrain:addWritingRule, emailBrain:setWritingRule, emailBrain:deleteWritingRule, emailBrain:getCategories
emailBrain:saveCategories, emailBrain:addCategoryViaPrompt, emailBrain:fixCategory, emailBrain:fixItem
emailBrain:forgetItem, emailBrain:getSkills, emailBrain:getLibrarySkills, emailBrain:installSkill
emailBrain:removeSkill, emailBrain:saveCustomSkill, emailBrain:deleteCustomSkill, emailBrain:runSkill
emailBrain:setSkillSchedule, emailBrain:deleteSkillSchedule, emailBrain:confirmProposal, emailBrain:dismissProposal
nativeAgent:home, nativeAgent:home:skills, nativeAgent:home:librarySkills, nativeAgent:home:todosCached
nativeAgent:home:refreshTaxonomy, nativeAgent:home:todoUpdate, nativeAgent:home:replyTarget, nativeAgent:learning:list
nativeAgent:learning:forget, nativeAgent:learning:observe, nativeAgent:learning:moveCategory, nativeAgent:getTriage
nativeAgent:triage, nativeAgent:history, nativeAgent:chat, nativeAgent:chatHistory
nativeAgent:chatShow, nativeAgent:memoryGet, nativeAgent:memorySet, bot:getAccess
bot:setupText, bot:setEnabled, bot:setServeHost, bot:mintGrant
bot:configureProactive, bot:rotateGrant, bot:revokeGrant, bot:deleteGrant
bot:probeServe, bot:draftComposeSeed, bot:dismissDraftProposal, compose:open
compose:pullSeed, compose:setTitle, reader:open, reader:pullSeed
reader:copyLocalMessageLink, mail-list:copyAsTable, reader:privateChecklist, reader:clearLocalMessageLink
translate:open, translate:pullSeed, translate:report
```

### Renderer event subscriptions (27)

```text
timeline:progress, host:updatePrepareForInstall, host:updateResume, host:updateState
mail:accountsUpdated, mail:localFoldersUpdated, mail:folderManagementChanged, mail:emailsUpdated
mail:notificationClicked, mail:bodyUpdated, mail:attachmentProgress, mail:actionsSettled
mail:syncStatus, mail:bodySyncStatus, mail:translate:event, translate:update
aiDraftWrite:event, emailBrain:updated, emailBrain:refreshState, emailBrain:rebuildState
emailBrain:scheduleFired, nativeAgent:homeUpdated, host:menuAction, app:confirmQuitScheduled
app:dismissQuitScheduled, compose:requestClose, reader:openFailed
```

### Dedicated renderer methods (15)

| Method | Transport | Channel |
| --- | --- | --- |
| `reportUpdateReady` | send | `host:updateStartupReady` |
| `replyUpdatePreparation` | send | `host:updatePrepared` |
| `replyQuitScheduledShown` | send | `app:quitScheduledShown` |
| `replyQuitScheduled` | send | `app:quitScheduledChoice` |
| `openComposeWindow` | invoke | `compose:open` |
| `pullComposeSeed` | invoke | `compose:pullSeed` |
| `allowComposeClose` | send | `compose:allowClose` |
| `setComposeTitle` | invoke | `compose:setTitle` |
| `openReaderWindow` | invoke | `reader:open` |
| `openEmailForReader` | invoke | `mail:openEmail` |
| `pullReaderSeed` | invoke | `reader:pullSeed` |
| `arrangeReaderPair` | invoke | `reader:arrangePair` |
| `openTranslateWindow` | invoke | `translate:open` |
| `pullTranslateSeed` | invoke | `translate:pullSeed` |
| `reportTranslate` | invoke | `translate:report` |

### AI Setup methods (15)

| Method | Transport | Channel |
| --- | --- | --- |
| `get` | invoke | `host:aiGetConfig` |
| `save` | invoke | `host:aiSaveConfig` |
| `test` | invoke | `host:aiTest` |
| `listModels` | invoke | `host:aiListModels` |
| `consentStatus` | invoke | `host:aiConsentStatus` |
| `consentGrant` | invoke | `host:aiConsentGrant` |
| `consentRevoke` | invoke | `host:aiConsentRevoke` |
| `chatgptStatus` | invoke | `host:chatgptStatus` |
| `chatgptStart` | invoke | `host:chatgptStart` |
| `chatgptCallback` | invoke | `host:chatgptCallback` |
| `chatgptCancel` | invoke | `host:chatgptCancel` |
| `chatgptSignOut` | invoke | `host:chatgptSignOut` |
| `chatgptSelect` | invoke | `host:chatgptSelect` |
| `chatgptPreferences` | invoke | `host:chatgptPreferences` |
| `chatgptResumeUsage` | invoke | `host:chatgptResumeUsage` |

### Receipt PDF methods (4)

| Method | Transport | Channel |
| --- | --- | --- |
| `bytes` | invoke | `receipt-pdf:bytes` |
| `ready` | invoke | `receipt-pdf:ready` |
| `save` | invoke | `receipt-pdf:save` |
| `cancel` | invoke | `receipt-pdf:cancel` |
