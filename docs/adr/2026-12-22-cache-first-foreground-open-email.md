# Cache-first foreground open email

## Context

Opening an email from the message list or peek dialog could stall on a blank `"Loading message…"` placeholder even when the message body or preview snippet was already cached locally:

1. `openMessage` only set `cacheOnly: true` during reader history navigation, sending normal clicks on already complete local rows through the 4-worker `SpokePool` and `slow_db_pool`.
2. Opening an incomplete row immediately replaced `#reader` with `paintReaderPending` (`"Loading message…"`) instead of rendering cached text or `snippet` while the full body downloads.
3. Foreground `mail:openEmail` could re-fetch complete cached bodies when legacy rows lacked `recipient_headers_json`, and could wait behind long-running background folder syncs or superseded rapid-click fetches.

## Decision

1. **Fast-cache routing for complete rows**:
   - `openMessage` separates `historyNav` (`!!navigation`) from `fastCacheOpen` (`historyNav || (!full && knownView?.bodyComplete === true && !knownView?.isDraft && !!knownView?.accountId && knownView.accountId !== "__morrow_local__")`).
   - Complete local rows pass `cacheOnly: true` to take the `<1 ms` main-IPC fast cache lane while keeping `setRead` and error handling governed by `historyNav`.
   - If a non-history `cacheOnly: true` response reveals `bodyComplete === false` (stale list metadata), the renderer paints the cached response immediately and triggers a non-blocking Stage-2 `mail:openEmail({ includeThread: false, preferCache: true, surface: "reader" })` upgrade.
2. **Opt-in two-stage `preferCache` open with non-blocking loading indicator**:
   - For incomplete non-draft rows with cached body text/HTML or a non-empty `snippet`, `openMessage` and `peekMessage` paint immediately at `0 ms` with a subtle non-blocking `.reader-body-loading` (`role="status"`, `"Loading full message…"`) banner instead of blanking `#reader` / `#agent-peek-body` with `.body-pending`.
   - `mail:openEmail` receives optional additive fields `preferCache: true` and `surface: "reader" | "peek"` when `known` is present and `!full` (preserving byte-for-byte identical payloads when `known == null` or `full === true`).
   - Stage-2 completion or failure arrives through the existing `mail:bodyUpdated` → `mail:readCachedBody` → `applyCachedBody` path, clearing `.reader-body-loading` and preserving reader scroll position.
   - `paintReaderPending` (`"Loading message…"`) is reserved for zero-content opens (after `OPEN_SPINNER_DELAY_MS`) and detached reader window boot pre-seeding.
3. **Unread integrity guard**:
   - When opening an unread message with only a snippet (`!listedHasBody(email) && email.bodyLoading === true`), `setRead(email, true)` is deferred until `applyCachedBody` confirms `listedHasBody(next) === true` for the active open generation. If Stage 2 fails before any body is available, the reader shows `Retry download` and leaves the message unread.
4. **Reply-header decoupling and compose `inReplyTo` backfill**:
   - Ordinary reading opens do not force a network re-fetch for missing `recipient_headers_json`. When `initializeComposeIdentity` catches `error.code === "read"` on `reply` / `all` and performs its single `mail:openEmail({ full: true, retry: true, includeThread: false })` fetch, it backfills `state.composeMeta.inReplyTo` (`refreshed.email.messageId`) and `state.composeMeta.threadId` (`refreshed.email.threadId`) before retrying `mail:getComposeContext`.
5. **Security and wire invariants**:
   - Drafts and scheduled Outbox messages never use preview-first Stage-2 replacement.
   - All Stage-1 and Stage-2 HTML continues through `window.morrowMailSanitizer.append` and `renderRemoteGate`.
   - `preferCache`, `surface`, and `bodyLoading` are optional additive fields so backend and frontend slices merge independently in any order.

## Consequences

- Complete cached messages open on the fast local cache path without queueing behind background mail workers.
- Incomplete cached messages paint headers, actions, and cached preview/snippet at `0 ms` and upgrade seamlessly in place without breaking unread guarantees, remote-image gating, or reply threading headers.
