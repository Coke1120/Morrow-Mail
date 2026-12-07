# Preserve the desktop renderer bridge during the Rust migration

Status: ABI and inventory reviewed in [#882](https://github.com/Coke1120/Morrow-Mail/pull/882) and [#944](https://github.com/Coke1120/Morrow-Mail/pull/944). Native migration remains in progress. [Migration tracker #874](https://github.com/Coke1120/Morrow-Mail/issues/874) · [Bridge ADR #881](https://github.com/Coke1120/Morrow-Mail/issues/881)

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
| AI Setup | `get` → `host:aiGetConfig`; `save` → `host:aiSaveConfig`; `test` → `host:aiTest`; `listModels` → `host:aiListModels`; `consentStatus` → `host:aiConsentStatus`; `consentGrant` → `host:aiConsentGrant`; `consentRevoke` → `host:aiConsentRevoke`; `chatgptStatus` → `host:chatgptStatus`; `chatgptStart` → `host:chatgptStart`; `chatgptCallback` → `host:chatgptCallback`; `chatgptCancel` → `host:chatgptCancel`; `chatgptSignOut` → `host:chatgptSignOut`; `chatgptSelect` → `host:chatgptSelect`; `chatgptPreferences` → `host:chatgptPreferences`; `chatgptResumeUsage` → `host:chatgptResumeUsage` | Singleton [AI Setup](../../host/main.js) has its own [preload](../../host/setup-preload.js), all 15 methods use invoke and overlap the generic shell allowlist. Verify public config, consent and account boundaries, and the parent/focus lifecycle. |
| Receipt PDF | `bytes` → invoke `receipt-pdf:bytes`; `ready` → invoke `receipt-pdf:ready`; `save` → invoke `receipt-pdf:save`; `cancel` → invoke `receipt-pdf:cancel` | [Receipt PDF host](../../host/receipt-pdf.js) and [preload](../../host/receipt-pdf-preview-preload.js). File menu is gated on Reader proof. The preview uses its own session and exact `morrow://receipt-preview/receipt-pdf-preview.html` main frame. Bytes are a one-time `Uint8Array` or `null`, readiness is boolean, save returns `{}` or `{ error }`, and cancellation closes it. Navigation invalidates the preview and teardown disposes its session handlers. |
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

The acceptance criteria below apply to the full bridge. See the [parity matrix](#parity-matrix) for the merged subset and its evidence.

| Surface and replacement entry | Existing baseline checks | Native acceptance on WKWebView and WebView2 |
| --- | --- | --- |
| Typed bridge dispatcher and subscription registry | [IPC diagnostics](../../scripts/check-ipc-diagnostics.js), [boot checks](../../scripts/check-boot-path.js), census below | Boot the unchanged renderer; compare each allowlisted command's input, result and error; reject an unknown command; register the same callback twice, dispose one, then close/reload and confirm no stale delivery. |
| Desktop shell/window controller: Compose, Reader and Translate | [Compose](../../scripts/check-compose-window.js), [Reader](../../scripts/check-reader-links-electron.cjs), [Translate](../../scripts/check-translate-window.cjs), [local message link](../../scripts/check-local-message-link.js) | Open/pull/close the correct role, reject a stale requester, retain parent focus and keyboard/accessibility behavior, and verify deep-link routing on cold and warm launch. |
| Desktop receipt preview and scoped native file dialog | [Receipt PDF](../../scripts/check-receipt-pdf.js) | Preserve one-shot bytes and readiness, block bytes/save after navigation, cancel without a write and save identical fixture output with the approved destination. |
| Desktop lifecycle, update gate, notifications | [Update quiescence](../../scripts/check-update-quiescence.js), [scheduled quit](../../scripts/check-quit-scheduled.js), [mail notifications](../../scripts/check-mail-notifications.js) | Verify native startup/activate, close-to-hide and explicit quit, event sender/nonce, stale and absent acknowledgements, notification activation, and suspend/resume. Updater trust and distribution need separate approval and evidence. |
| Mail and profile services, including read-only Templates command | [Templates Electron smoke](../../scripts/check-mail-templates-electron.cjs), [operation receipts](../../scripts/check-operation-receipts.js), [MBOX](../../scripts/check-mbox-rust.js), [ZIP](../../scripts/check-zip-rust.js) | The [merged Templates slice](2026-12-04-rust-template-list-bridge.md) ([#880](https://github.com/Coke1120/Morrow-Mail/pull/880)) verifies an optional Rust helper on the Electron Templates page; JavaScript remains the default. The native development hosts also exercise the Templates page. Verify the dedicated Compose picker separately. Repeat equivalent fixture comparisons for remaining mail, storage and ingest/export commands. |
| Settings, AI Setup, Brain, Agent, Calendar, Timeline, Draft Write and translation services | [AI Consent](../../scripts/check-ai-consent.js), [Settings consent](../../scripts/check-ai-consent-settings.js), [Calendar consent](../../scripts/check-mail-calendar-consent.js), [Brain refresh](../../scripts/check-brain-refresh.js), [Agent actions](../../scripts/check-agent-actions.js), [Timeline](../../scripts/timeline.test.js), [Compose translation](../../scripts/check-compose-translation.js) | Compare scoped grants, validation, status, cancellation and asynchronous events using synthetic inputs, including wrong-window requests and settings retained after restart. |
| Bot management commands at the desktop bridge boundary | [Bot bridge](../../scripts/check-bot-bridge.js), [Bot send authorization](../../scripts/check-bot-send-authorization.js), [MCP](../../scripts/check-mcp.js) | Compare the management response and grant boundaries. HTTP and stdio contracts remain separate acceptance items under #874. |

## Parity matrix

Implementation snapshot: [`rust@d486c989512be714e42738caf5d804feb26e8adf`](https://github.com/Coke1120/Morrow-Mail/commit/d486c989512be714e42738caf5d804feb26e8adf). The [invoke census](#generic-invoke-census), [events](#event-cross-reference) and [dedicated transports](#dedicated-transports-and-windows) give the current Electron owners for the entire bundled ABI. For every name outside the corresponding native and helper rows below, the status is **Electron only**: no implemented Rust entry, migration PR or native parity receipt. The [acceptance map](#acceptance-map) gives the planned service boundary and the legacy checks for these groups.

The source census is 283 generic invokes, 27 event subscriptions and 15/15/4 dedicated methods (`morrow`/`aiSetup`/`receiptPdf`). Of the 283 generic invokes, 45 have a main-window dispatcher branch and 29 have a standalone Reader branch, including 27 shared names (47 distinct names in either role). This includes guarded routes and fixture/null replies. The other 236 generic invokes have no native dispatcher branch. One event has a synthetic producer. A PR or run in this matrix demonstrates only the stated scenario and platform; a linked harness identifies how to repeat the check.

### Native development bridge

Both development launchers load the renderer in [WKWebView](../../rust/desktop-macos/README.md) or [WebView2](../../rust/desktop-windows/README.md). Both expose `window.morrow.invoke/on` plus the dedicated `openReaderWindow(seed)` and `pullReaderSeed()` methods. The hosts select the role before dispatch to [`Desktop::reply` or `Desktop::reply_reader`](../../rust/desktop-fixture/templates.rs). Invokes outside the respective role's rows reject with `Unsupported channel`. Subscriptions outside the single supported event return a no-op disposer. [#947](https://github.com/Coke1120/Morrow-Mail/pull/947) exercised the two native dedicated wrappers through the Reader open/seed lifecycle on the macOS ARM64 ZIP and [Windows x64 NSIS](https://github.com/Coke1120/Morrow-Mail/actions/runs/47375763349). `openEmailForReader(payload)` remains Electron-only even though native `mail:openEmail` reads the scoped fixture body. Its local-link binding, the other 12 dedicated `morrow` methods, all 15 `aiSetup` methods and all four `receiptPdf` methods have no native implementation or parity receipt.

#### Main window

| Channel | Electron entry | Native development entry and status | Evidence |
| --- | --- | --- | --- |
| `mail:listTemplates` | Main's sender check → mail engine `listMailTemplates` | `Desktop::list_templates` → `morrow-template-list` over stdin/stdout. Stock mode uses fixed rows. In `--dev-profile`, [`template_snapshot::read`](../../rust/desktop-fixture/template_snapshot.rs) supplies read-only SQLite rows for the scoped account; the isolated-mail mode returns an empty list. | [#893](https://github.com/Coke1120/Morrow-Mail/pull/893), [#897](https://github.com/Coke1120/Morrow-Mail/pull/897), [native smoke](../../rust/desktop-fixture/smoke.js) checks the real page and rejection paths. [#949](https://github.com/Coke1120/Morrow-Mail/pull/949) verified SQLite sorting, Unicode/HTML, empty/wrong account and write rejection on WKWebView and [installed WebView2](https://github.com/Coke1120/Morrow-Mail/actions/runs/47379875594). |
| `mail:localFolders` | Mail engine `localAnswer` | `local_folders::list` → `morrow-local-folder-list` for a disposable `--dev-profile`; otherwise a success envelope with null. Sidebar counts and order come from the synthetic SQLite snapshot in development-profile mode. | [#921](https://github.com/Coke1120/Morrow-Mail/pull/921), [renderer and SQLite verification](../../scripts/check-native-local-folders.py). |
| `config:getTheme` | [IPC bus](../../host/ipc.js) → [settings](../../host/settings.js) | `Desktop::new` loads theme for smoke or calls [`dev_profile::read_theme`](../../rust/desktop-fixture/dev_profile.rs) for the disposable profile. Default development mode replies null. No native theme write. | [#901](https://github.com/Coke1120/Morrow-Mail/pull/901), [#915](https://github.com/Coke1120/Morrow-Mail/pull/915), [native smoke](../../rust/desktop-fixture/smoke.js) checks rendered theme and write rejection. |
| `mail:getSyncStatus` | Mail engine sync status | Fixed success/null reply in `Desktop::invoke`; `Desktop::reply` also attaches a synthetic event for each read. | [#899](https://github.com/Coke1120/Morrow-Mail/pull/899), [native smoke](../../rust/desktop-fixture/smoke.js). |
| `mail:listAccounts`, `mail:openEmail` | Mail engine account list and open routes; Main also handles Reader admission | `Desktop::message` → [`cached_mail::body`](../../rust/desktop-fixture/cached_mail.rs) in development-profile mode. That mode and stock use the fixed synthetic account `populated` with exact Inbox (`fixture-inbox`) and Archive (`fixture-archive`) folder IDs. In a disposable profile, reads plain text for a cached message in either exact folder of that account from the same SQLite snapshot as the list. Without the snapshot, the stock body is the fixed Archive message. | [#943](https://github.com/Coke1120/Morrow-Mail/pull/943) ([stock Reader run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47371973426)), [#952](https://github.com/Coke1120/Morrow-Mail/pull/952) ([Archive run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47388953241)), [#954](https://github.com/Coke1120/Morrow-Mail/pull/954) ([Inbox run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47391828301)), [native cache acceptance](../../scripts/check-native-cached-mail.py), [stock native smoke](../../rust/desktop-fixture/smoke.js). |
| `mail:listFromCache` | Mail engine cache page | `Desktop::invoke` → [`cached_mail::page`](../../rust/desktop-fixture/cached_mail.rs) reads summary-only offset pages of 1–2,000 rows for one exact fixture folder of `populated` from the bounded synthetic `cached-mail.sqlite` snapshot in a disposable `--dev-profile`. Opens the snapshot in memory. Date descending is the default. Subject and Sender support both directions with SQLite `COLLATE NOCASE` and a binary ID tie-break in the requested direction. Subject uses `COALESCE(subject, '')`. Sender uses `COALESCE(NULLIF(from_display_name, ''), from_addr, '')`. Older snapshots without `from_display_name` use `COALESCE(from_addr, '')` for Sender. Without the file, returns the fixed fixture rows. | [#951](https://github.com/Coke1120/Morrow-Mail/pull/951) ([paging run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47386330076)), [#956](https://github.com/Coke1120/Morrow-Mail/pull/956) ([Subject run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47397365299)), [#993](https://github.com/Coke1120/Morrow-Mail/pull/993) ([Sender run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47446756057)), [native cache acceptance](../../scripts/check-native-cached-mail.py). |
| `mail:listThreadMessages`, `morrow:configGetConversationViewEnabled` | Mail engine conversation read and saved setting | The main window reads the disposable development profile’s `conversationView` boolean, defaulting to true. `Desktop::thread` → [`cached_mail::thread`](../../rust/desktop-fixture/cached_mail.rs) uses the same synthetic snapshot, matching account `populated` and the exact thread across Inbox and Archive. Plain-text details preserve `from` and return the normalized sender address when the synthetic label contains one. The plain-text contract uses `thread_id`, `snippet`, and nullable `gmail_id`. Rows are oldest first with insertion order for ties. Valid Gmail IDs collapse copies and the selected copy retains the first copy’s position. `headersOnly: true` omits body fields. `mail:openEmail` supplies the stored thread ID so the renderer loads the headers through its existing fallback. Missing scope, missing snapshots and older snapshots without a thread column return an empty list. Invalid requests and broken schemas reject. The host-only alias remains outside the renderer bridge. | [#960](https://github.com/Coke1120/Morrow-Mail/pull/960), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47407387005), [native cache and Electron parity](../../scripts/check-native-cached-mail.py). |
| `mail:search`, `mail:searchLocal` | Mail engine search | `IsolatedMail::invoke` searches the checkpointed synthetic mailbox with optional account and folder scope. | [macOS cached search comparison](../../scripts/check-native-mail-search.cjs). |
| `mail:readCachedBody` | Mail engine `cachedBody` | `IsolatedMail::invoke` reads stored plain text or HTML and headers from the checkpointed synthetic mailbox. It uses the exact account and message ID across folders and requires body epoch zero. It returns the Electron success envelope or the corresponding `email-gone` or `message_changed` failure envelope. | [macOS Electron/WKWebView comparison on the same checkpoint](../../scripts/check-native-mail-search.cjs) covers INBOX, Archive, Sent, To/Cc/Bcc, header fields and invalid scope or epoch. |
| `mail:searchSender` | Mail engine `searchSender` | Isolated Mail searches admitted synthetic accounts for exact From addresses and returns at most 50 rows with the account and resume state. It reloads buffered row IDs from the checkpoint and verifies the sender and account. Electron still owns provider lookups and remote retry cursors. Large native histories use a checkpoint offset to keep continuation requests within the 4 KiB bridge limit. Stock, writer snapshot, Reader and Compose reject this channel. | [macOS Electron/WKWebView comparison](../../scripts/check-native-mail-search.cjs) covers mixed case, a named sender, a second page, normalized Message-ID deduplication and the invalid-address envelope. |
| `mail:suggestRecipients` | Mail engine recipient-suggestion worker | Isolated Mail and its Compose window read From, To, Cc and Bcc headers from admitted synthetic accounts. Drafts are excluded. The query groups Gmail copies by account and provider ID, ranks by recency and distinct sightings, and returns at most eight suggestions. Both lookups use ICU4X default Unicode collation for ties. Stock, writer snapshot and Reader reject this channel. | [macOS Electron/WKWebView comparison](../../scripts/check-native-mail-search.cjs) covers names, Unicode, casing, the limit and draft and account exclusion. |
| `morrow:configGetDateFormat` | Saved display preference in Electron settings | Main Mail and Standalone Reader read the disposable development profile’s `dateFormat` on startup. Matches the existing trimmed tokens and defaults to System for missing or invalid values. The existing renderer applies it in Settings, the mail list and both Readers. Stock launch keeps its renderer default. | [#964](https://github.com/Coke1120/Morrow-Mail/pull/964), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47416446184), [native cache and Electron parity](../../scripts/check-native-cached-mail.py). |
| `morrow:configGetTimeFormat` | Saved display preference in Electron settings | Main Mail and Standalone Reader read the disposable development profile’s `timeFormat` on startup. The read accepts trimmed `12h` and `24h` and falls back to System for missing or invalid values. The existing renderer applies it in Settings, today’s mail list timestamps and both Readers. Stock launch keeps its renderer default. | [#970](https://github.com/Coke1120/Morrow-Mail/pull/970), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47428810591), [native cache and Electron parity](../../scripts/check-native-cached-mail.py). |
| `morrow:configGetMailView` | Saved reading layout in Electron settings | The main Mail window restores Right preview, Bottom preview or Separate window and the saved list height from the read-only development profile. Invalid or missing values use Right preview and 320px. The unchanged Mail toolbar reflects the selection, inline previews stay in Mail, and Separate window opens the scoped Reader. | [#974](https://github.com/Coke1120/Morrow-Mail/pull/974), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47431740809), [native cache and Electron parity](../../scripts/check-native-cached-mail.py). |
| `morrow:configGetCompactMessageList` | Saved list density in Electron settings | The disposable development profile restores the stored boolean, defaulting to compact for missing or non-boolean values. Mail rows and the existing Settings checkbox reflect the same preference. The standalone Reader keeps access to the shared preference reply. | [#978](https://github.com/Coke1120/Morrow-Mail/pull/978), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47434411034), [native cache and Electron parity](../../scripts/check-native-cached-mail.py). |
| `morrow:configGetShowFolderChips` | Saved folder chip visibility in Electron settings | The read-only development profile restores the stored boolean and defaults to showing chips for missing or non-boolean values. General reflects the same preference. In Mail, the Inbox and Archived chips select the corresponding fixture cache folders and mark the active chip with `aria-current`. Sidebar navigation is available with chips hidden. | [#982](https://github.com/Coke1120/Morrow-Mail/pull/982), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47438215678), [native cache and Electron parity](../../scripts/check-native-cached-mail.py). |
| `morrow:configGetMailHiddenColumns` | Saved hidden columns in Electron settings | Main Mail reads `mailHiddenColumns` from the disposable profile. It returns exact array members in star, date, recipient, sender, location order, once each. Missing or non-array values return an empty array, and Subject stays visible. Stock returns null. The standalone Reader and setter reject. | [#987](https://github.com/Coke1120/Morrow-Mail/pull/987), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47443279097), [native cache and Electron parity](../../scripts/check-native-cached-mail.py). |
| `mail:listImapSmtpPresets` | Mail engine preset dispatch | The main window returns the 13 ordered preset metadata cards in the existing success envelope. The dispatcher embeds the shared Electron catalog at compile time and deserializes it in memory. No runtime I/O or helper call. The renderer appends Custom, and standalone Reader rejects the channel. | [#962](https://github.com/Coke1120/Morrow-Mail/pull/962), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47410459802), [native Settings smoke](../../rust/desktop-fixture/smoke.js). |
| `mail:listSnoozed`, `morrow:configGetSnoozeEffective` | Mail engine active snooze records | In the main window with a disposable `--dev-profile`, calls [`cached_mail::active_snoozes`](../../rust/desktop-fixture/cached_mail.rs) to read the ordinary `snooze` table from the same bounded in-memory snapshot. Returns `{ success: true, data: { records } }` with `threadId`, `accountId`, `state: "snoozed"`, and `snoozedUntil`. Matches the account byte-for-byte and uses a strict lexical `until_iso > now` cutoff with UTC ISO milliseconds, ordered by `until_iso` ascending. Missing or mismatched accounts return an empty list before opening the snapshot. Missing files and older snapshots without a `snooze` object return an empty list. A non-table object or a malformed query fails closed. Stock and standalone Reader return success/null for the record list. The main-window setting uses the disposable profile’s `snooze` boolean (defaults to false); stock and standalone Reader return raw null for the setting. Snooze writes, the Snoozed folder listing, and scheduling are outside this route. | [#958](https://github.com/Coke1120/Morrow-Mail/pull/958), [WebView2 run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47400067402), [native cache acceptance](../../scripts/check-native-cached-mail.py). |
| `mail:getBodySyncStatus`, `mail:oauthStatus`, `mail:takeNotificationTarget`, `mail:listScheduled` | Mail engine | Fixed success/null replies. | [native dispatcher](../../rust/desktop-fixture/templates.rs); shell scaffolding. |
| `morrow:configGetOnboarding`, `morrow:configGetChangelogSeen`, `app:getVersion` | IPC bus, JS settings and Electron version; see census | Fixed onboarding object and version strings. | [native dispatcher](../../rust/desktop-fixture/templates.rs); shell scaffolding. |
| `host:updateGetState`, `morrow:configGetAccent`, `morrow:configGetAiWriteAutoOpenOnReply`, `morrow:configGetAutoLoadRemoteImages`, `morrow:configGetComposeQuoteWidth`, `morrow:configGetDefaultScheduleDelayMinutes`, `morrow:configGetLayoutPanes`, `morrow:configGetMailColumnOrder`, `morrow:configGetMailColumnWidths`, `morrow:configGetMailNotificationPreview`, `morrow:configGetMailNotificationsEnabled`, `morrow:configGetMarkReadCompletesAgentTodos`, `morrow:configGetSidebarAccountFoldersExpanded`, `morrow:configGetSidebarCollapsedFolders`, `morrow:configGetSidebarGmailFoldersExpanded`, `morrow:configGetSidebarOutlookFoldersExpanded`, `morrow:configGetSyncHorizonDays`, `morrow:configGetTranslateTargetLanguage`, `morrow:configGetUndoSendDelaySeconds` | Updater or IPC bus → JS settings; see census | Fixed null replies. | [native dispatcher](../../rust/desktop-fixture/templates.rs); shell scaffolding. |
| `reader:open` | [Reader host](../../host/reader-window.js) | `Desktop::reply` uses the same account/message admission as `mail:openEmail`. It binds the exact pair to the child seed before asking the host to create one Reader window. An invalid pair or an already-open Reader is rejected. The main window cannot pull the Reader seed. | [#947](https://github.com/Coke1120/Morrow-Mail/pull/947), [native cache acceptance](../../scripts/check-native-cached-mail.py). |

| Event | Electron producer | Native development entry and status | Evidence |
| --- | --- | --- | --- |
| `mail:syncStatus` | Mail engine publishes actual sync progress | `Desktop::reply` → platform WebView → [`installFixtureEvents`](../../rust/desktop-fixture/events.js). Synthetic completion on a read in stock and `--dev-profile`; no running sync. Isolated-mail mode suppresses the event. | [#899](https://github.com/Coke1120/Morrow-Mail/pull/899), [native smoke](../../rust/desktop-fixture/smoke.js) checks delivery and disposal per registration. |
| `compose:requestClose` | [Compose host](../../host/compose-window.js) | A native close attempt sends an event with no payload to that Compose window. Native hosts defer the event while its page loads. | [Native smoke](../../rust/desktop-fixture/smoke.js) checks Keep editing, retry, Discard and disposal per registration. |
| All other events in the [event cross-reference](#event-cross-reference) | Listed JS producers | No native producer or subscription. | Electron baseline only. |

#### Standalone Reader window

The child opens the same renderer at `?role=reader`. [macOS](../../rust/desktop-macos/src/webview.m) checks the issuing WebView, its main frame and the exact entry URL. [Windows](../../rust/desktop-windows/src/webview.rs) checks the top document URL and requires the active Reader generation. Closing the child clears its seed and returns focus to the main window.

| Reader channel | Native development entry and status |
| --- | --- |
| `reader:pullSeed`, `mail:openEmail` | Returns the fixture seed, including `keepUnread`. Body reads require the seed's exact account/message pair. The same synthetic snapshot admits cached plain-text bodies from the exact Inbox and Archive folders of `populated`. Without the snapshot, the stock fallback is the fixed Archive body. |
| `mail:readCachedBody` | In isolated checkpoint mode, uses the same cached-body handler after verifying the request matches the Reader's bound account and message. |
| `mail:listAccounts`, `config:getTheme` | Uses the shared main-window handlers for Reader initialization. |
| `mail:previewAttachmentData` | `Desktop::preview_attachment` → [`cached_mail::preview_zip`](../../rust/desktop-fixture/cached_mail.rs) lists bounded ZIP entries for the bound account/message in `--dev-profile`. [#967](https://github.com/Coke1120/Morrow-Mail/pull/967) verified Unicode entries and rejection of wrong scope, missing attachments and invalid ZIPs on WKWebView and [installed WebView2](https://github.com/Coke1120/Morrow-Mail/actions/runs/47428336915). No native attachment save or network path. |
| `mail:localFolders`, `mail:listSnoozed` | Returns success with null, including with a disposable development profile. |
| `morrow:configGetSnoozeEffective`, `morrow:configGetConversationViewEnabled` | Returns raw null, including with a disposable development profile. |
| `morrow:configGetDateFormat`, `morrow:configGetTimeFormat` | Uses the shared saved date and time handlers and evidence above. |
| `morrow:configGetAccent`, `morrow:configGetAiWriteAutoOpenOnReply`, `morrow:configGetAutoLoadRemoteImages`, `morrow:configGetComposeQuoteWidth`, `morrow:configGetDefaultScheduleDelayMinutes`, `morrow:configGetLayoutPanes`, `morrow:configGetMailNotificationPreview`, `morrow:configGetMailNotificationsEnabled`, `morrow:configGetMarkReadCompletesAgentTodos`, `morrow:configGetSidebarAccountFoldersExpanded`, `morrow:configGetSidebarCollapsedFolders`, `morrow:configGetSidebarGmailFoldersExpanded`, `morrow:configGetSidebarOutlookFoldersExpanded`, `morrow:configGetSyncHorizonDays`, `morrow:configGetTranslateTargetLanguage`, `morrow:configGetUndoSendDelaySeconds` | Uses the shared fixed preference replies. |
| `morrow:configGetCompactMessageList`, `morrow:configGetShowFolderChips` | Uses the saved booleans from the same disposable profile as Mail. |

[#947's native smoke](../../rust/desktop-fixture/smoke.js) opens the child from the Reader toolbar and by double-clicking a mail row. It checks the Unicode body, seed, title, rejected account/message mismatches, writes, main-only reads and nested opening, then verifies the main window still works. The child has no native event producer. The hosts handle `reader:smokeStatus` only for the main window in smoke mode to count completed child runs.

Run the cached-mail acceptance harness in a graphical session with Electron and its SQLite addon installed for the checkout. The harness computes the legacy Electron replies in a separate disposable mail store before launching the native window. Check both native PASS banners, then close the windows. The fixture database hash and absence of SQLite sidecars are checked on exit. The optional folder-chips argument accepts `default`, `true`, `false` or `invalid`. To exercise hidden chips with the other preferences at their defaults, append `default default default default false` to the launcher command below. The trailing hidden-columns argument accepts `default` (missing setting), `hidden` (mixed array with Sender hidden), or `invalid` (non-array). Append `default default default default default hidden` to exercise hidden Sender with the other preferences at their defaults.

```sh
cargo build --locked --manifest-path rust/desktop-macos/Cargo.toml --bins
python3 scripts/check-native-cached-mail.py rust/desktop-macos/target/debug/morrow-desktop-macos
```

```powershell
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path rust/desktop-windows/Cargo.toml --bins
py -3 scripts/check-native-cached-mail.py rust/desktop-windows/target/x86_64-pc-windows-msvc/debug/morrow-desktop-windows.exe
```

#### Standalone Compose window

Both native hosts open the renderer at `?role=compose` in a separate window. The native host identifies the sender and the [Rust dispatcher](../../rust/desktop-fixture/compose.rs) ties the seed to that window. Compose uses the same read-only account and preference handlers as Reader initialization.

| Compose channel | Native development entry and status |
| --- | --- |
| `compose:open` | Copies a JSON object seed and returns `{ok: true, id}`. The fixture strips `draftBodyEpoch` because it has no resumed-draft authority. |
| `compose:pullSeed` | Returns a fresh copy only in its own Compose window and null in Main or Reader. |
| `compose:setTitle` | Updates only the sender's Compose caption. A non-string uses the default title. |
| `compose:allowClose` | The renderer acknowledges close without waiting for a reply. The host closes that window and clears its seed. |

The native smoke opens two windows with distinct synthetic seeds, checks the renderer and the native captions, keeps one draft open and then discards both. Selection translation, draft persistence and sending remain on the Electron path.

### Rust helpers reached from the Electron host

Electron owns admission, response envelopes and orchestration for all rows below. Helpers use explicit opt-ins unless a row names a bundled default. Their evidence covers individual operations through Electron; native bridge coverage is listed separately above.

| Channel or trigger | Electron entry → opt-in Rust entry | Evidence and retained ownership |
| --- | --- | --- |
| `mail:listTemplates` | `host/main.js` → `host/mail/engine.js` → `morrow-template-list` | [#880 and differential run](2026-12-04-rust-template-list-bridge.md); JS fetches rows, the helper shapes the list. |
| `mail:localFolders` | `host/mail/engine.js` → `host/mail/local-folders-rust.js` → `morrow-local-folder-list` | [#887](https://github.com/Coke1120/Morrow-Mail/pull/887), [catalog differential](../../scripts/check-local-folder-list-rust.cjs); JS owns the live store and edits. |
| `mail:listImapSmtpPresets` | `host/mail/engine.js` → `host/mail/imap-smtp-presets-rust.js` → `morrow-imap-smtp-presets` | [#923](https://github.com/Coke1120/Morrow-Mail/pull/923), [Settings IPC smoke](../../scripts/check-imap-smtp-presets-electron.cjs); the preset reply alone goes through Rust. |
| `mail:listFromCache` | `host/mail/engine.js` → `host/mail/cached-page-rust.js` → `morrow-cached-mail-page` | [#913](https://github.com/Coke1120/Morrow-Mail/pull/913), [cached-page differential](2026-12-04-rust-cached-mail-page.md); eligible single-folder date pages only, aggregate/filter/reveal paths stay JS. |
| `mail:listThreadMessages`, host-only `mail:getLocalThreadMembers` | `host/mail/engine.js` → `host/mail/db.js` → same SQLite helper | [#925](https://github.com/Coke1120/Morrow-Mail/pull/925), [thread IPC differential](../../scripts/check-cached-thread-electron.cjs); Rust reads account-scoped rows, while JS selects copies and shapes results. Reader window routing and body reads stay with Electron. |
| `mail:mboxStart`, `mail:exportLocalMbox` | Mail engine → `host/mail/mbox-reader.js` → `morrow-mbox-scan` for import and export verification; `host/mail/mbox-export.js` → `morrow-mboxrd-frame` for exported body framing | [#873 scanner checks](2026-12-04-mbox-rust-line-scanning.md), [#885](https://github.com/Coke1120/Morrow-Mail/pull/885), [#991](https://github.com/Coke1120/Morrow-Mail/pull/991) proved bundled framing and JS fallback with byte-identical MBOX exports on macOS ARM64 ZIP. [#996](https://github.com/Coke1120/Morrow-Mail/pull/996) verified bundled scanner and framing in [Windows x64 NSIS](https://github.com/Coke1120/Morrow-Mail/actions/runs/47449220586); Portable evidence covers the payload only. JS owns jobs, progress, MIME, files and writes. See [export ADR](2026-12-05-electron-rust-mbox-export.md). |
| `mail:mboxStart` after `mail:emlPick` | Mail engine → `host/mail/eml-source.js` → `morrow-eml-header` | [#889 and EML import differential](2026-12-04-eml-rust-headers.md); packaged helper selection/fallback verified on macOS ARM64 ZIP [#988](https://github.com/Coke1120/Morrow-Mail/pull/988) and Windows x64 NSIS [#994](https://github.com/Coke1120/Morrow-Mail/pull/994). The [Windows Portable UI run](https://github.com/Coke1120/Morrow-Mail/actions/runs/47458806239) verified import/reopen from Archive and exact SQLite contents; its subject OCR assertion failed (off-screen). JS owns parsing and import. |
| `mail:previewAttachedMessage` | Mail engine → `host/mail/attached-message-preview.js` → `morrow-attached-message-date` | [#905 and EML preview differential](2026-12-04-attached-message-date-rust.md); [#981](https://github.com/Coke1120/Morrow-Mail/pull/981) verified the bundled Date result at IPC. [#984](https://github.com/Coke1120/Morrow-Mail/pull/984) verified that the macOS ARM64 ZIP and [Windows x64 NSIS](https://github.com/Coke1120/Morrow-Mail/actions/runs/47440824215) each displayed the same valid Date across four helper paths (bundled, disabled, absent, and unusable). The macOS Electron regression run from source verified that missing and invalid dates displayed `Unknown date`. JS builds the preview. |
| `mail:downloadAttachmentsZip`, `mail:previewAttachmentData` | Mail engine → `host/mail/zip-worker.js` or `host/mail/attachment-data-preview.js` → `morrow-zip-crc32` | [#877 worker and cancellation checks](2026-12-04-zip-rust-checksums.md), [#909](https://github.com/Coke1120/Morrow-Mail/pull/909), [preview differential](../../scripts/check-attachment-data-preview-electron.cjs); checksums only, JS owns ZIP creation and preview validation. |
| `mail:previewAttachmentData` (ZIP directory) | Mail engine → `host/mail/attachment-data-preview.js` → `morrow-zip-directory` | [#973](https://github.com/Coke1120/Morrow-Mail/pull/973), [#977 bundled Reader route](2026-12-05-electron-rust-zip-directory.md) verified macOS ARM64 ZIP and Windows x64 NSIS with real helper, missing and invalid fallback. Separate from [#967](https://github.com/Coke1120/Morrow-Mail/pull/967)'s native Reader snapshot route. |
| `calendar:list` for Outlook | Calendar sidecar → `host/mail/calendar-api.js` → `morrow-calendar-dates` | [#895 and date differential](2026-12-04-calendar-dates-rust.md), [#903](https://github.com/Coke1120/Morrow-Mail/pull/903) opt-in local macOS package; provider calls, Google and calendar writes stay JS. |
| Incremental IMAP inbox sync (service trigger) | Mail engine → `host/mail/inbox-rules.js` → `morrow-inbox-rule-match` | [#892 and planner differential](2026-12-04-rust-inbox-rules.md); JS owns rule editing, planning and actions. |
| MCP stdio `initialize`, `ping` (outside the UI ABI) | `scripts/morrow-mcp.js` → `host/bot/mcp-client.js` → `morrow-mcp-initialize` | [#922](https://github.com/Coke1120/Morrow-Mail/pull/922), [#939 and stdio differential](2026-12-04-rust-mcp-initialize.md); [#946](https://github.com/Coke1120/Morrow-Mail/pull/946) verified the included helper and missing-helper fallback on macOS ARM64 ZIP and [Windows x64 NSIS](https://github.com/Coke1120/Morrow-Mail/actions/runs/47377203734). The adapter still needs external Node for framing, routing, grants and tool calls. Bot management invokes and the HTTP bridge remain JS. |

### Product startup and open coverage

- [`package.json`](../../package.json) still starts Electron with `npm start` → [`host/main.js`](../../host/main.js) → the JS bridge and mail/profile services. Ordinary Electron packages follow that entry too. No product startup path selects the native bridge. The experimental calendar package still launches Electron.
- The macOS ARM64 development ZIP ([#932](https://github.com/Coke1120/Morrow-Mail/pull/932), [#938](https://github.com/Coke1120/Morrow-Mail/pull/938)) and Windows x64 development NSIS installer ([#935](https://github.com/Coke1120/Morrow-Mail/pull/935), [#941](https://github.com/Coke1120/Morrow-Mail/pull/941)) launch their own development hosts. The explicit `--startup-upgrade-fixture` path starts `morrow-startup-upgrade-fixture` against a sealed disposable copy before launching the synthetic shell. [Startup smoke](../../scripts/check-startup-upgrade-rust.js) checks upgrade and recovery on that path. The shell does not open the upgraded copy as a live mailbox. Live profile opening, product upgrade/recovery and packaged default cutover remain unwired.
- [#997](https://github.com/Coke1120/Morrow-Mail/pull/997) adds explicit `--isolated-mail-profile`: [`IsolatedMail::invoke`](../../rust/desktop-fixture/isolated_mail.rs) reads a stable checkpointed synthetic `mail.sqlite` in the OS temporary directory. It serves `mail:listAccounts`, `mail:listFromCache`, `mail:openEmail` and the bound Reader open/pull flow for synthetic INBOX only. The journal is checked for pending work and never replayed by the launcher. macOS ZIP and [Windows x64 NSIS](https://github.com/Coke1120/Morrow-Mail/actions/runs/47451077342) exercised both Readers and rejected active/pending journals and temporary checkpoints. [Separate installed replay acceptance](https://github.com/Coke1120/Morrow-Mail/actions/runs/47454448005) replayed a frame externally before both Readers opened the resulting checkpoint; it also checked raw-journal refusal. [#999](https://github.com/Coke1120/Morrow-Mail/pull/999) additionally verified the relocated ad-hoc sealed macOS development ZIP and both Readers. This evidence covers disposable data and development packaging.
- The native shell has no production account/provider access, live profile cache-backed list or Reader, writes, Compose/Translate windows, AI Setup or receipt preview. Product focus, deep links, notification activation, update/quit handshakes and the remaining event/error/cancellation semantics still need native acceptance. Legacy baseline commands and owner links remain in this ADR.

Run `node scripts/check-desktop-bridge-census.js` from a checkout to compare the documented channel sets against the three Electron preloads and the native dispatcher's literal channel branches for each window and the event allowlist. It reads source text and exits nonzero on drift. It does not launch either desktop or validate behavioral parity.

## Generic invoke census

All 283 literal invoke names in the bundled allowlist are listed below by Electron routing group. The linked source gives the handlers, feature gates and fallback outputs. Consult the parity matrix for Rust entries and receipts; its Electron-only status applies to the remainder of each group. Dedicated helper-only channels are listed above.

### `timeline` (11)

[IPC bus](../../host/ipc.js) → [Timeline service](../../host/timeline/service.js).

```text
timeline:check, timeline:search, timeline:source, timeline:prepare
timeline:download, timeline:generate, timeline:cancel, timeline:list
timeline:get, timeline:delete, timeline:export
```

### `app` (1)

[IPC fallback](../../host/ipc.js) → Electron app version (package version fallback).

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
