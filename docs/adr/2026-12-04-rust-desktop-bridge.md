# Preserve the desktop renderer bridge during the Rust migration

Status: Proposed. [Migration tracker #874](https://github.com/Coke1120/Morrow-Mail/issues/874) · [Bridge ADR #881](https://github.com/Coke1120/Morrow-Mail/issues/881)

## Context

The `rust` baseline (`30df33fb19af860551859258ff23d6dc2cdb80e3`) still starts Electron through [host/main.js](../../host/main.js). The bundled HTML/CSS/JS renderer uses [renderer/preload.js](../../renderer/preload.js). The main process scans the active preload for channel literals, leaves dedicated channels with their registered owners, and admits other calls through the update gate to [host/ipc.js](../../host/ipc.js). The host also registers a compatibility `send`/`sendSync` path in that loop (including `null` on a closed update gate), outside the bundled renderer's public `window.morrow` ABI. The opt-in `MORROW_ASAR` path serves `morrow://local` and uses the external archive's preload. The census below covers the bundled first-party preloads only.

## Decision

Keep the existing renderer and preserve its JavaScript API at the native window boundary. A bridge implementation must present these globals in the permitted document before renderer startup, keep the same method signatures and preserve when a call resolves, rejects or sends without a reply. Define a typed Rust request, response and event payload per migrated command, with internal window/frame identity derived from the host and independent of the message payload. Route each command to its owning desktop or backend service and translate its result at the bridge, preserving the renderer-visible shape. The native transport and WebView toolkit can be chosen independently of this contract.

- `morrow.invoke(channel, payload)` returns a Promise. Unsupported channels reject with `Error("Unsupported channel")`. An admitted channel may return a scalar, object, `null`, or a feature envelope. For example, mail uses `{ success: true, data }` and failures such as `{ success: false, error: { code, message, status, retryable } }`. The Templates sender guard rejects the call, while Templates service errors resolve with a mail failure envelope. Dedicated windows can use `{ ok, id }` or `{ ok: false, message }` and pull methods can return `null`. Preserve typed bytes, omitted values and explicit `null` by command. `host/ipc.js` explicitly falls back to empty mail results, disabled flags, or `null` in some cases. An allowlisted name alone establishes exposure, not an implemented service.
- `morrow.on(channel, handler)` registers a fresh wrapper for each valid callback, supplies only `data`, and returns a function removing that exact wrapper. Invalid channels or non-functions return a no-op disposer. Removal is per registration, so disposing one registration leaves other listeners active. The attachment flow filters by `requestId` and disposes in `finally` ([renderer/app.js](../../renderer/app.js), `startAttachmentTask` path). Preserve each producer's window targeting. Scope the native listener lifetime to its document and drop stale delivery after navigation, close or renderer failure.
- Keep the desktop shell responsible for window placement, focus, menus, clipboard, chooser and save dialogs, OS notifications, protocol entry and update/quit lifecycle. Keep mail/SQLite/provider writes, credential access, Calendar, AI and Bot services behind their existing admission boundaries until individually ported. Expose only the relevant bridge in each trusted view, with the current sender/frame checks carried into the matching command. A native command's capability comes from the host-owned window and frame, with role changes driven by navigation lifecycle.
- For every subsequent port, record the exact channel, current handler, native command/service, fixture and disposition under #874. Compare resolved data, rejection, errors, event order/recipient, cancellation and restart against the same pinned Electron fixture. Start with a read-only command. Keep the Electron route as the baseline through native parity testing and retain it until an approved cutover.

## Dedicated transports and windows

| Window or lifecycle | Renderer API → actual channel | Host and observed contract |
| --- | --- | --- |
| Compose | `openComposeWindow(seed)` → invoke `compose:open`; `pullComposeSeed()` → `compose:pullSeed`; `setComposeTitle(title)` → `compose:setTitle`; `allowComposeClose()` → send `compose:allowClose`; listens to `compose:requestClose` | [Compose host](../../host/compose-window.js), `?role=compose`. Seed is copied from the sender's record or returns `null`. Title coerces a non-string to an empty string; the host returns a boolean. A guarded close requests renderer settlement before the acknowledgement closes the window. `compose:translateSelection` uses the generic invoke, with Compose frame/current-selection checks for translation and attachment review. |
| Reader | `openReaderWindow(seed)` → invoke `reader:open`; `pullReaderSeed()` → `reader:pullSeed`; `arrangeReaderPair()` → `reader:arrangePair`; `openEmailForReader(payload)` → `mail:openEmail` with `bindReaderLocalLink: true`; listens for `reader:openFailed` | [Reader host](../../host/reader-window.js), `?role=reader`. Seed is sender-bound and includes account/message IDs and optional flags. Arrange returns an `ok` result or a user-facing reason. Failed load notifies the opener. Reader source proof for local links, private checklist and receipt PDF expires when the tracked frame changes or closes. `reader:arrangePair` is helper-only. |
| Translate | `openTranslateWindow(seed)` → invoke `translate:open`; `pullTranslateSeed()` → `translate:pullSeed`; `reportTranslate(payload)` → `translate:report`; listens for `translate:update` | [Translate host](../../host/translate-window.js), `?role=translate`. Pull returns the sender's public snapshot or `null`. A report resolves `{ success: true, data: true }`. Preserve request ID correlation and the window's current snapshot across load. `mail:translate:event` is a separate translation-service event. |
| Update | `reportUpdateReady()` → send `host:updateStartupReady`; `replyUpdatePreparation({nonce, ok})` → send `host:updatePrepared` for string nonce and boolean `ok` | [Main](../../host/main.js), [Updater](../../host/updater.js), [Update gate](../../host/update-quiescence.js). Preserve the main-frame readiness check, sender/frame and nonce matching, timeout/destroy cleanup, and resume after cancellation/failure. |
| Scheduled quit | `replyQuitScheduledShown({nonce})` → send `app:quitScheduledShown`; `replyQuitScheduled({nonce, choice})` → send `app:quitScheduledChoice` with a string nonce and `quit`, `stay` or `view` | [Main](../../host/main.js), `rendererQuitChoice` flow. Bind the confirmation to the originating shell frame and nonce, dismiss the matching dialog on timeout and remove temporary listeners. Keep macOS close-to-hide separate from explicit quit. |
| AI Setup | `aiSetup.get/save/test/listModels` → `host:aiGetConfig/aiSaveConfig/aiTest/aiListModels`; `consentStatus/consentGrant/consentRevoke` → `host:aiConsentStatus/aiConsentGrant/aiConsentRevoke`; `chatgptStatus/chatgptStart/chatgptCallback/chatgptCancel/chatgptSignOut/chatgptSelect/chatgptPreferences/chatgptResumeUsage` → same method names prefixed with `host:` | Singleton [AI Setup](../../host/main.js) has its own [preload](../../host/setup-preload.js), all 15 methods use invoke and overlap the generic shell allowlist. Verify public config, consent and account boundaries, and the parent/focus lifecycle. |
| Receipt PDF | `receiptPdf.bytes/ready/save/cancel` → invoke `receipt-pdf:bytes/ready/save/cancel` | [Receipt PDF host](../../host/receipt-pdf.js) and [preload](../../host/receipt-pdf-preview-preload.js). File menu is gated on Reader proof. The preview uses its own session and exact `morrow://receipt-preview/receipt-pdf-preview.html` main frame. Bytes are a one-time `Uint8Array` or `null`, readiness is boolean, save returns `{}` or `{ error }`, and cancellation closes it. Navigation invalidates the preview and teardown disposes its session handlers. |
| Desktop-only lifecycle | OS launch, menu actions, notification activation and local-message URLs | [Main](../../host/main.js) wires shell boot, single instance, activate, suspend/resume and close; the boot-status window has no preload. [Local message link handling](../../host/local-message-link.js) handles the separate `morrow-message:` scheme, with profile-scoped resolution. Preserve controlled external HTTP(S)/mailto handoffs, internal asset isolation and per-window focus/placement. |

The 15 dedicated `morrow` methods above use 10 invoke wrappers and 5 one-way sends. Nine of those invoke wrappers reuse an allowlisted channel and `reader:arrangePair` adds one.

## Event cross-reference

| Producer or owner | Channels | Delivery and parity focus |
| --- | --- | --- |
| [Timeline service](../../host/timeline/service.js) | `timeline:progress` | Requester-targeted progress; cancel or close during work. |
| [Updater](../../host/updater.js), [update gate](../../host/update-quiescence.js), [main](../../host/main.js) | `host:updatePrepareForInstall`, `host:updateResume`, `host:updateState`, `host:menuAction` | Prepare/resume carry the nonce, updater publishes state, menu dispatch sends the action to the shell. |
| [Mail engine](../../host/mail/engine.js), [actions](../../host/mail/actions.js), [attachment requests](../../host/mail/attachment-requests.js), [main](../../host/main.js) | `mail:accountsUpdated`, `mail:localFoldersUpdated`, `mail:folderManagementChanged`, `mail:emailsUpdated`, `mail:notificationClicked`, `mail:bodyUpdated`, `mail:attachmentProgress`, `mail:actionsSettled`, `mail:syncStatus`, `mail:bodySyncStatus` | Keep mail broadcasts separate from a shell-only notification click and requester-scoped attachment progress. Check correlated request IDs, settlement outcomes and listener cleanup. |
| [Mail translation](../../host/translate.js), [Translate host](../../host/translate-window.js), [Draft Write](../../host/draft-write.js) | `mail:translate:event`, `translate:update`, `aiDraftWrite:event` | Preserve service-event payloads separately from a dedicated Translate window snapshot. |
| [Brain](../../host/brain.js), [Agent](../../host/agent.js) | `emailBrain:updated`, `emailBrain:refreshState`, `emailBrain:rebuildState`, `emailBrain:scheduleFired`, `nativeAgent:homeUpdated` | Retain refresh/rebuild/schedule notifications and Agent home updates without exposing them to the isolated PDF view. |
| [Main](../../host/main.js), [Compose host](../../host/compose-window.js), [Reader host](../../host/reader-window.js) | `app:confirmQuitScheduled`, `app:dismissQuitScheduled`, `compose:requestClose`, `reader:openFailed` | Quit confirmation/dismissal keyed by nonce, close request to Compose, and failed open to the Reader opener. |

## Acceptance map

The replacement entries below identify planned responsibilities. The Rust desktop commands and native parity are pending under #874.

| Surface and replacement entry | Existing baseline checks | Native acceptance on WKWebView and WebView2 |
| --- | --- | --- |
| Typed bridge dispatcher and subscription registry | [IPC diagnostics](../../scripts/check-ipc-diagnostics.js), [boot checks](../../scripts/check-boot-path.js), census below | Boot the unchanged renderer; compare each allowlisted command's input, result and error; reject an unknown command; register the same callback twice, dispose one, then close/reload and confirm no stale delivery. |
| Desktop shell/window controller: Compose, Reader and Translate | [Compose](../../scripts/check-compose-window.js), [Reader](../../scripts/check-reader-links-electron.cjs), [Translate](../../scripts/check-translate-window.cjs), [local message link](../../scripts/check-local-message-link.js) | Open/pull/close the correct role, reject a stale requester, retain parent focus and keyboard/accessibility behavior, and verify deep-link routing on cold and warm launch. |
| Desktop receipt preview and scoped native file dialog | [Receipt PDF](../../scripts/check-receipt-pdf.js) | Preserve one-shot bytes and readiness, block bytes/save after navigation, cancel without a write and save identical fixture output with the approved destination. |
| Desktop lifecycle, update gate, notifications | [Update quiescence](../../scripts/check-update-quiescence.js), [scheduled quit](../../scripts/check-quit-scheduled.js), [mail notifications](../../scripts/check-mail-notifications.js) | Verify native startup/activate, close-to-hide and explicit quit, event sender/nonce, stale and absent acknowledgements, notification activation, and suspend/resume. Updater trust and distribution need separate approval and evidence. |
| Mail and profile services, including read-only Templates command | [Templates Electron smoke](../../scripts/check-mail-templates-electron.cjs), [operation receipts](../../scripts/check-operation-receipts.js), [MBOX](../../scripts/check-mbox-rust.js), [ZIP](../../scripts/check-zip-rust.js) | The [merged Templates slice](2026-12-04-rust-template-list-bridge.md) ([#880](https://github.com/Coke1120/Morrow-Mail/pull/880)) verifies an optional Rust helper on the Electron Templates page; JavaScript remains the default. Extend parity through the dedicated Compose picker, then through the native bridge. Repeat equivalent fixture comparisons for remaining mail, storage and ingest/export commands. |
| Settings, AI Setup, Brain, Agent, Calendar, Timeline, Draft Write and translation services | [AI Consent](../../scripts/check-ai-consent.js), [Settings consent](../../scripts/check-ai-consent-settings.js), [Calendar consent](../../scripts/check-mail-calendar-consent.js), [Brain refresh](../../scripts/check-brain-refresh.js), [Agent actions](../../scripts/check-agent-actions.js), [Timeline](../../scripts/timeline.test.js), [Compose translation](../../scripts/check-compose-translation.js) | Compare scoped grants, validation, status, cancellation and asynchronous events using synthetic inputs, including wrong-window requests and settings retained after restart. |
| Bot management commands at the desktop bridge boundary | [Bot bridge](../../scripts/check-bot-bridge.js), [Bot send authorization](../../scripts/check-bot-send-authorization.js), [MCP](../../scripts/check-mcp.js) | Compare the management response and grant boundaries. HTTP and stdio contracts remain separate acceptance items under #874. |

## Generic invoke census

All 283 literal invoke names in the bundled allowlist are listed below. The owner column is the routing boundary for the group; individual handlers, feature-gated branches and fallback outputs are defined in the linked source. Dedicated helper-only channels are listed above.

### `timeline` (11)

[Timeline service](../../host/timeline/service.js).

```text
timeline:check, timeline:search, timeline:source, timeline:prepare
timeline:download, timeline:generate, timeline:cancel, timeline:list
timeline:get, timeline:delete, timeline:export
```

### `app` (1)

[IPC fallback](../../host/ipc.js) and Electron app version.

```text
app:getVersion
```

### `host` (20)

[Updater](../../host/updater.js), [AI and account handlers](../../host/main.js), [debug log](../../host/debug-log.js).

```text
host:updateGetState, host:updateCheck, host:updateInstall, host:updateManual
host:aiGetConfig, host:chatgptStatus, host:chatgptStart, host:chatgptCallback
host:chatgptCancel, host:chatgptSignOut, host:chatgptSelect, host:chatgptPreferences
host:chatgptResumeUsage, host:aiSaveConfig, host:aiTest, host:aiListModels
host:aiConsentStatus, host:aiConsentGrant, host:aiConsentRevoke, host:getDebugLog
```

### `config` (2)

[Settings](../../host/settings.js) via the IPC bus.

```text
config:getTheme, config:setTheme
```

### `morrow` (58)

[Settings](../../host/settings.js) and [IPC fallback](../../host/ipc.js), after service dispatch.

```text
morrow:configGetAccent, morrow:configSetAccent, morrow:configGetTimeFormat, morrow:configSetTimeFormat
morrow:configGetDateFormat, morrow:configSetDateFormat, morrow:configGetTranslateTargetLanguage, morrow:configSetTranslateTargetLanguage
morrow:configGetConversationViewEnabled, morrow:configSetConversationViewEnabled, morrow:configGetAutoLoadRemoteImages, morrow:configSetAutoLoadRemoteImages
morrow:configGetUndoSendDelaySeconds, morrow:configSetUndoSendDelaySeconds, morrow:configGetSnoozeEffective, morrow:configSetSnoozeEffective
morrow:configGetAiWriteAutoOpenOnReply, morrow:configSetAiWriteAutoOpenOnReply, morrow:configGetShowFolderChips, morrow:configSetShowFolderChips
morrow:configGetSidebarGmailFoldersExpanded, morrow:configSetSidebarGmailFoldersExpanded, morrow:configGetSidebarOutlookFoldersExpanded, morrow:configSetSidebarOutlookFoldersExpanded
morrow:configGetMarkReadCompletesAgentTodos, morrow:configSetMarkReadCompletesAgentTodos, morrow:configGetSidebarCollapsedFolders, morrow:configSetSidebarCollapsedFolders
morrow:configGetSidebarAccountFoldersExpanded, morrow:configSetSidebarAccountFoldersExpanded, morrow:configGetComposeQuoteWidth, morrow:configSetComposeQuoteWidth
morrow:configGetBrainRefreshCadence, morrow:configSetBrainRefreshCadence, morrow:configGetSyncHorizonDays, morrow:configSetSyncHorizonDays
morrow:configGetCompactMessageList, morrow:configSetCompactMessageList, morrow:configGetMailNotificationsEnabled, morrow:configSetMailNotificationsEnabled
morrow:configGetMailNotificationPreview, morrow:configSetMailNotificationPreview, morrow:configGetDefaultScheduleDelayMinutes, morrow:configSetDefaultScheduleDelayMinutes
morrow:configGetLayoutPanes, morrow:configSetLayoutPanes, morrow:configGetMailView, morrow:configSetMailView
morrow:configGetMailColumnOrder, morrow:configSetMailColumnOrder, morrow:configGetMailColumnWidths, morrow:configSetMailColumnWidths
morrow:configGetMailHiddenColumns, morrow:configSetMailHiddenColumns, morrow:configGetOnboarding, morrow:configSetOnboarding
morrow:configGetChangelogSeen, morrow:configSetChangelogSeen
```

### `mail` (112)

[Mail engine](../../host/mail/engine.js) with later owners including [translation](../../host/translate.js) and [IPC fallback](../../host/ipc.js); [main](../../host/main.js) handles Reader-linked intercepts and Templates admission.

```text
mail:getNotificationSettings, mail:takeNotificationTarget, mail:listAccounts, mail:localFolders
mail:mboxPick, mail:emlPick, mail:mboxJobs, mail:mboxStatus
mail:mboxStart, mail:mboxCancel, mail:mboxDiscard, mail:manageLocalFolder
mail:transferToLocal, mail:crossMailboxCopy, mail:crossMailboxMove, mail:moveLocalMessage
mail:exportLocalMessage, mail:exportLocalMbox, mail:reviewForwardOriginals, mail:stageForwardOriginals
mail:getComposeContext, mail:listImapSmtpPresets, mail:discoverMail, mail:connectImapSmtp
mail:addAccount, mail:migrateGmail, mail:cancelOAuth, mail:oauthStatus
mail:googleOauthStatus, mail:importGoogleOauth, mail:clearGoogleOauth, mail:grantOrganize
mail:grantVacation, mail:vacationGet, mail:vacationPut, mail:listProviderFolders
mail:folderManagement, mail:createProviderFolder, mail:renameProviderFolder, mail:deleteProviderFolder
mail:moveProviderFolder, mail:moveFolder, mail:modifyMessageLabels, mail:moveProviderMessage
mail:listInboxRules, mail:saveInboxRule, mail:deleteInboxRule, mail:grantRules
mail:removeAccount, mail:setAccountLabel, mail:setOnline, mail:listFromCache
mail:getSyncStatus, mail:getBodySyncStatus, mail:getIncompleteBodyTarget, mail:listFromNetwork
mail:openEmail, mail:unsubscribe, mail:readCachedBody, mail:sentFollowups
mail:prepareDraft, mail:prepareForward, mail:dsnRedraft, mail:markRead
mail:markReadBatch, mail:toggleStar, mail:toggleStarBatch, mail:search
mail:searchLocal, mail:searchSender, mail:suggestRecipients, mail:listThreadMessages
mail:downloadAttachment, mail:revealSavedAttachment, mail:downloadAttachmentsZip, mail:attachmentSaveList
mail:fetchAttachmentBytes, mail:previewAttachedMessage, mail:previewAttachmentData, mail:cancelAttachmentRequest
mail:uploadAttachment, mail:openAttachmentExternally, mail:archive, mail:archiveBatch
mail:threadArchive, mail:delete, mail:deleteBatch, mail:threadTrash
mail:moveToFolder, mail:undoRemoval, mail:snoozeThread, mail:unsnoozeThread
mail:listSnoozed, mail:upsertDraft, mail:readDraftWording, mail:send
mail:scheduleSend, mail:listScheduled, mail:cancelScheduled, mail:restoreScheduled
mail:editScheduled, mail:listTemplates, mail:saveTemplate, mail:deleteTemplate
mail:listSignatures, mail:upsertSignature, mail:deleteSignature, mail:translateStart
mail:translateCancel, mail:prepareSummary, mail:summarizeEmail, mail:cancelSummary
```

### `compose` (4)

[Compose host](../../host/compose-window.js).

```text
compose:translateSelection, compose:open, compose:pullSeed, compose:setTitle
```

### `emailBrain` (26)

[Brain](../../host/brain.js) via the IPC bus.

```text
emailBrain:getComposeSettings, emailBrain:saveComposeSettings, emailBrain:getCached, emailBrain:getRefreshStatus
emailBrain:refresh, emailBrain:rebuild, emailBrain:addWritingRule, emailBrain:setWritingRule
emailBrain:deleteWritingRule, emailBrain:getCategories, emailBrain:saveCategories, emailBrain:addCategoryViaPrompt
emailBrain:fixCategory, emailBrain:fixItem, emailBrain:forgetItem, emailBrain:getSkills
emailBrain:getLibrarySkills, emailBrain:installSkill, emailBrain:removeSkill, emailBrain:saveCustomSkill
emailBrain:deleteCustomSkill, emailBrain:runSkill, emailBrain:setSkillSchedule, emailBrain:deleteSkillSchedule
emailBrain:confirmProposal, emailBrain:dismissProposal
```

### `calendar` (6)

[Mail engine dispatch](../../host/mail/engine.js) through the [Calendar sidecar](../../host/mail/sidecar.js), with [IPC fallback](../../host/ipc.js).

```text
calendar:status, calendar:connect, calendar:list, calendar:createEvent
calendar:updateEvent, calendar:deleteEvent
```

### `aiDraftWrite` (3)

[Draft Write](../../host/draft-write.js) via the IPC bus.

```text
aiDraftWrite:start, aiDraftWrite:cancel, aiDraftWrite:replySuggestions
```

### `nativeAgent` (19)

[Agent](../../host/agent.js) and [IPC fallback](../../host/ipc.js).

```text
nativeAgent:home, nativeAgent:home:skills, nativeAgent:home:librarySkills, nativeAgent:home:todosCached
nativeAgent:home:refreshTaxonomy, nativeAgent:home:todoUpdate, nativeAgent:home:replyTarget, nativeAgent:learning:list
nativeAgent:learning:forget, nativeAgent:learning:observe, nativeAgent:learning:moveCategory, nativeAgent:getTriage
nativeAgent:triage, nativeAgent:history, nativeAgent:chat, nativeAgent:chatHistory
nativeAgent:chatShow, nativeAgent:memoryGet, nativeAgent:memorySet
```

### `bot` (12)

[Bot management](../../host/bot/manage.js) via the IPC bus.

```text
bot:getAccess, bot:setupText, bot:setEnabled, bot:setServeHost
bot:mintGrant, bot:configureProactive, bot:rotateGrant, bot:revokeGrant
bot:deleteGrant, bot:probeServe, bot:draftComposeSeed, bot:dismissDraftProposal
```

### `reader` (5)

[Reader host](../../host/reader-window.js) and [main](../../host/main.js).

```text
reader:open, reader:pullSeed, reader:copyLocalMessageLink, reader:privateChecklist
reader:clearLocalMessageLink
```

### `mail-list` (1)

[Main](../../host/main.js) and first-party shell clipboard handling.

```text
mail-list:copyAsTable
```

### `translate` (3)

[Translate host](../../host/translate-window.js).

```text
translate:open, translate:pullSeed, translate:report
```
