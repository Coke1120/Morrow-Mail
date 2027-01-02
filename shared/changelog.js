// What's new copy, keyed by the package.json version (no leading v).
// On each release, add that version's user-facing lines in the same change as the bump.
// A missing or empty entry does not open a dialog. This file does not fetch GitHub.
(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowChangelog = api;
})(typeof window === "object" ? window : globalThis, function () {
  const NOTES = {
    "2.4.7": [
      "Keep everyday mail reading and triage fast and uncluttered with always-visible Reply, Reply All, Forward, Archive, and Delete actions in the Reader toolbar, a grouped More menu, default-expanded compact attachment chips with direct preview and Save controls, horizontal scrolling for wide HTML email tables, single-row multi-select actions, and calmer hover rows and Undo send toast positioning (#1645, #1647, #1652, #1656).",
      "Write and manage drafts more smoothly in Compose with a full-height scrollable layout and pinned footer, cleaner recipient, table-paste (1px borders), and attachment helper prompts, one-click saved-draft conflict resolution, and instant responsive filter switching (#1649, #1652, #1656).",
      "Polish Calendar, Agent, Timeline, Rules, and AI Setup with unified theme accent colors, WCAG AA dark-mode contrast for custom accents and disabled controls, cleaner Calendar event details and sticky dialog footers, a calm no-AI Agent setup card, compact 1280x800 AI Setup layout, and consistent centered loading spinners and vector icons across views (#1641, #1644, #1646, #1648, #1653, #1654, #1655).",
      "Upgrade attachment, image, and PDF previews with immediate centered loading indicators, cached PDF resize layout, crisp vector toolbar icons, and proper CSV header-toggle alignment, alongside smoother UI springs, active dialog and toast obstacle avoidance for the Cursor Companion, and full Reduced Motion compliance (#1642, #1651, #1653).",
      "Refine native macOS window behavior with live Light/Dark NSAppearance and window background syncing, safe minimum window dimensions, Cmd+Shift+R reload, Edit -> Find (Cmd+F), About Morrow Mail menu routing, and resilient offline snooze-flush test coverage (#1643, #1650, #1655).",
    ],
    "2.4.6": [
      "Fix IMAP account connection and sync failures on mailboxes with large folder trees or RFC 3501 / Dovecot literal folder names by raising bounded IMAP LIST response limits (16,384 lines / 8 MiB total, preserving 64 KiB single-line and literal caps) and parsing literal folder names within a single line-budget slot (#1639).",
    ],
    "2.4.5": [
      "Create inbox rules directly from any message menu with one-tap Subject and To suggestions, preview matching downloaded Inbox messages, and batch-apply rules safely in chunks with mid-run Stop and Escape cancellation (#1616).",
      "Read long threads and tables more comfortably with collapsible trailing quoted history (auto-expanding on Find matches), Select all and Clear actions in the table column picker, sticky headers and a First row as headers toggle in CSV/TSV previews, and cleaner table pasting in Compose (#1627, #1628).",
      "Enjoy smoother narrow-window layouts, dark mode, and Reduced Motion across the app—including active filter and view count badges, accessible popover focus wrapping, scrollable narrow mail lists and Calendar views, non-clipping Compose attachment pills, and synced theme and Reduced Motion in Receipt PDF and AI Setup windows (#1615, #1621, #1622, #1626, #1631, #1632, #1636, #1637).",
      "Accelerate browsing, search, sync, and archive workflows across Rust, SQLite, and the renderer—preserving warm database caches across flag updates, adding a deferred attachment metadata index and O(1) FTS pending queue, pooling cached body reads, streaming MBOX archives with up to 94% less memory, speeding up ZIP CRC32 by 7.6x, and lazily mounting mail row action controls (#1613, #1614, #1617–#1620, #1623–#1625, #1629, #1630, #1633–#1635).",
    ],
    "2.4.4": [
      "Stabilize macOS-15 AppleWebKit desktop smoke checks by trimming Reader body innerText before comparing rendered text in rust/desktop-fixture/smoke.js (#1609).",
      "First published release carrying the Apache 2.0-NC source-available license (LicenseRef-Apache-2.0-NC, where -NC denotes the No Claude exclusion and commercial use remains welcome, preserving earlier MIT and Apache-2.0 grants in LICENSE-MIT and LICENSE-APACHE-2.0), synchronized v2.4.x documentation, and the macOS AppleWebKit cursor-companion top-layer fix (#1605, #1607).",
    ],
    "2.4.3": [
      "Fix macOS AppleWebKit cursor-companion top-layer stability by skipping redundant manual popover promotion on pure AppleWebKit (where the companion already sits above the modal dialog shim) and deduplicating internal promotion calls, alongside stricter Reader body smoke diagnostics (#1607).",
      "Include the v2.4.2 Apache 2.0-NC source-available license transition (LicenseRef-Apache-2.0-NC, preserving earlier MIT and Apache-2.0 grants in LICENSE-MIT and LICENSE-APACHE-2.0) and v2.4.x documentation sync (README, MCP guide, and packaging notes), as v2.4.2 was held by the macOS release gate and not published.",
    ],
    "2.4.2": [
      "Transition Morrow Mail to the source-available Apache 2.0-NC license (LicenseRef-Apache-2.0-NC) while preserving earlier MIT and Apache-2.0 grants in LICENSE-MIT and LICENSE-APACHE-2.0 without withdrawing rights for prior releases.",
      "Update in-app About, What's new, Support, and native macOS/Windows packaged license notices to reflect the source-available Apache 2.0-NC license.",
      "Synchronize project documentation (README, MCP guide, and packaging notes) for the v2.4.x native Rust architecture and release history.",
    ],
    "2.4.1": [
      "Introduce the in-window chibi cursor companion (enabled by default with the Morrow Mail mascot), plus 6 switchable animal presets (Dog, Cat, Lion, Tiger, Elephant, and Panda) under Settings -> General -> Appearance.",
      "Keep background CPU usage at 0% by automatically switching to a static rest frame and pausing animations when the pointer is idle, leaves the window, loses focus, drags, or when Reduced Motion is active.",
      "Support importing custom animated GIFs (up to 512 KiB with automatic static rest-frame extraction and cross-window sync), one-click copying of a Suggested AI Prompt, and native .gif MIME allowlisting across macOS and Windows WebViews.",
    ],
    "2.4.0": [
      "Unify mail database access, runtime lifecycle, and file safety across all core and spoke crates with MailDbEngine dual-priority R/W routing, shared AppRuntime, morrow-fs-guard, IMMEDIATE write transactions, and SQLite hotspot/partial-index optimizations with incremental DomainMutation push updates.",
      "Deliver near-instant browsing, search, and triage with 60ms host push deltas, 0ms optimistic local Move with Undo grace window, ±2 neighbor message prefetching, FTS Top-K early termination, 1-RTT next-unread jump, hierarchical CancelTree request cancellation, and modular mail-list, reader, and attachment-preview controllers.",
      "Harden desktop security and resilience with dual-platform macOS and Windows WebView crash recovery, least-privilege Reader/Compose/Translate IPC channel whitelists with a 256 KiB payload tier, and Windows updater Ed25519 .sig cryptographic verification with anti-replay protection.",
      "Upgrade AI, Calendar, and everyday UX with real calendar skill events, enforced manual AI consent, Outlook full-body retrieval, IME-safe Escape handling, draft safety guards, PDF preview throttling, read-only INBOX rule preview and batch apply, dark-mode contrast fixes, and broad sync, rules, archive, and protocol reliability fixes.",
    ],
    "2.3.18": [
      "Speed up mail list browsing, filtering, and All Inbox views with zero-DDL Rust cache queries, SQLite UNION ALL merge-sorting, cached virtual folder totals, and guarded handling of interrupted list requests.",
      "Keep foreground reading and switching snappy during background sync with micro-batched sync writes, prepared statement caching, single-init mailbox action schemas with batch-end folder recomputes, warmed read-only cache pools with idle cleanup, asynchronous delete FTS updates, and INBOX-first multi-account sync.",
      "Accelerate email opening, bulk actions, and startup with single-parse HTML rendering and sanitizer optimizations, eliminated high-frequency FTS scans, in-memory attachment search indexing, coalesced account updates, batched bulk deletes with optimistic single-message deletion, flicker-free batched folder switching, and parallel cold startup.",
      "Open and read large messages (>3 MiB) reliably on IMAP and Gmail by selectively fetching text bodies and referenced inline CID images via IMAP BODYSTRUCTURE and lifting unnecessary full-message download failures for oversized attachments.",
    ],
    "2.3.17": [
      "Open emails faster with cache-first foreground loading, deferred reply-header backfill, and post-INBOX first-screen micro-warmup.",
      "Upgrade mail browsing and search with Unread folders sidebar mode, optional chronological date separators, per-folder remembered sort overrides, attachment filename search with match badges and Has files type filter chips, and mail list empty-state recovery actions.",
      "Preview .ics calendar attachments in a bounded card with Add event prefill and overlap checks, navigate and double-click zoom images in Fit mode, and enjoy improved dark/light contrast, unread/read hierarchy, keyboard focus restoration, AI setup dark theme, and PDF preview feedback.",
      "Harden security and reliability across macOS and Windows native IPC and window lifecycle guards, target-bound secret tombstones and Windows AV/SQLite journal retries, OAuth/IMAP/SMTP error classification and reconnect cleanup, compose blob ownership, mbox archive symlink checks, and Calendar, Agent, and Rules edge cases.",
    ],
    "2.3.16": [
      "Redesign the Agent workspace with a streamlined shell, Inbox Triage view, unified Review & Activity cards, Ask & Skills guidance, and a 3-step Bot Access Quick Connect flow with structured receipt cards.",
      "Preserve CJK and non-ASCII attachment filenames cleanly by restricting locked extensions to ASCII tokens, and prevent deleted drafts from resurrecting across concurrent windows by returning an explicit draft conflict.",
    ],
    "2.3.15": [
      "Fix Microsoft Outlook and Microsoft 365 sign-in and Reconnect 401 errors by resolving mailbox identity from the validated OIDC id_token instead of calling Microsoft Graph with an IMAP-scoped token.",
      "Match Microsoft 365 primary email aliases and login UPNs cleanly during Reconnect to prevent false account mismatch errors.",
    ],
    "2.3.14": [
      "Upgrade interactive toolbar and action icons with per-icon semantic SVG motion that respects reduced-motion preferences, and streamline AI and Agent pages with unified Skills controls and refined history and MCP layouts.",
      "Summarize 2 to 15 selected messages into a linked digest, preview AI skills safely with read-only dry runs before execution, and clean up mail faster with exact sender filtering and bulk-clean helpers.",
      "Harden native open/save dialogs with explicit authorization checks, enforce OS CSPRNG, manual AI consent, nofollow file opens, sidecar and job ID validation, loopback env gating in release builds, and bot-call safeguards.",
      "Fix IMAP draft folder syncing, RFC 2231/quoted header parsing, Trash COPYUID updates, Gmail 401 retries, Windows and desktop-runtime reader/close/scheduler races, cross-account filter resets, and recurring baseline CI and test-browser cleanup issues.",
    ],
    "2.3.13": [
      "Surface mail conversations that need follow-up (unowned requests and overdue sent threads with local closures and opt-in semantic checks), deliver quiet-first due reminder notifications, and wire a background skill schedule timer with Agent history tracking scheduled and manual skill outcomes alongside pending filing proposals.",
      "Preview Reply and Reply All changes directly inside the same draft, flag newer conversation messages in reply previews, add per-mailbox options to skip automatic reply signatures, and export original EML files from any mailbox.",
      "Show selected bot access and local MCP readiness, filter recent bot activity by bot and outcome, open mailto links from the Reader in Compose with clear error feedback, and fix search result scope and Outbox navigation.",
      "Speed up everyday browsing with batched Gmail label and background body writes, CJK FTS fast-path search, reduced native WebView IPC overhead, cached date formatting, and Reader metadata fast-patching, while hardening MIME/reply references, Gmail Bcc and IMAP rule boundaries, archive write contention, calendar PKCE, updater rollback journals, Windows secret share modes, background sync DB-open retries, and transient release upload retries.",
    ],
    "2.3.12": [
      "Speed up everyday mail browsing, search, and attachment handling with SQLite covering and partial indexes, a snooze-aware count cache, a split fast/slow read-only database pool that keeps searches from blocking the interface, Base64 attachment IPC with 3-tier preload decoding across connected accounts, Local Folders archives, and Compose inbox attachments, deferred message list column layout with cached startup settings, and bounded HTML style budgets for large incoming messages.",
      "Add subtle stationary pill hover and holdover micro-motion for toolbar buttons and icons, and run MBOX/EML archive imports asynchronously with live progress updates and cancellation.",
      "Harden security and reliability across EML preview, MIME and protocol parsing, SQLite storage authorization and atomic legacy replay, mailbox moves, undo, and IMAP folder renames, MBOX scan EINTR recovery, attachment and ZIP filename sanitization with a 128 MiB ZIP budget, remote image URL encoding, and OAuth credential preservation on transient read errors.",
      "Preserve rich text when re-selecting a Compose signature after choosing No signature, accept lowercase RFC 3339 UTC timestamps in Timeline AI, allow Reader Save EML dialogs cleanly, and fix Calendar timezone/multi-day display, Inbox Rules, Templates, and Scheduled Mail edge cases.",
    ],
    "2.3.11": [
      "Keep the Reader action bar pinned at the top while scrolling in both the main and standalone Reader windows, and stack the Find bar cleanly underneath without scrolling the message or shifting the layout when toggling Find.",
      "Support Local Folders in the attachment Save List, pre-check file freshness before saving with one-click retry for cancelled items, clarify the 64 MiB single-file and 128 MiB combined multi-file download limits, and allow cancelling in-progress remote attachment fetches, local saves, and open file dialogs cleanly.",
      "Name Save as ZIP archives after the message subject by default with unified multi-file progress updates, skip entries without attachment IDs, keep attachment and PDF previews synchronized across message switches and Agent Peek, and clear failed PDF preview pages cleanly.",
      "Extract PDF text lazily on demand when searching inside PDF previews, enable immediate image zoom shortcuts (+, -, 1, 0) anywhere in Preview, and lift 4 KiB Windows IPC payload limits for large attachment requests.",
    ],
    "2.3.10": [
      "Prevent background body sync from duplicating foreground message opens or reviving removed accounts, surface IMAP password authentication prompts during body sync, and return saved partial previews cleanly when malformed message parts are encountered.",
      "Keep Thunderbird-style colored quote bars distinct under Light and Dark High Contrast themes, sanitize HTML dir and CSS direction cleanly for RTL messages without leftover physical borders, and size Case-mode Timeline AI map-reduce calls accurately by message content.",
      "Bring the external browser to the foreground when connecting or reconnecting Google accounts on macOS and Windows, and keep AI Settings Automatic processing controls locked safely while unsaved connection edits or consent updates are pending.",
      "Clear loading spinners in Templates, Inbox Rules, Scheduled Mail, and Reader views, isolate Timeline Case lists across accounts and restore cancelled forms on reopen, cancel orphaned translation windows cleanly, preserve Agent and Brain statuses after closing Settings, guard busy dialogs against accidental Escape dismissal, and stabilize macOS automated live-smoke checks.",
    ],
    "2.3.9": [
      "Prevent background body sync from duplicating foreground message opens or reviving removed accounts, surface IMAP password authentication prompts during body sync, and return saved partial previews cleanly when malformed message parts are encountered.",
      "Keep Thunderbird-style colored quote bars distinct under Light and Dark High Contrast themes, sanitize HTML dir and CSS direction cleanly for RTL messages without leftover physical borders, and size Case-mode Timeline AI map-reduce calls accurately by message content.",
      "Bring the external browser to the foreground when connecting or reconnecting Google accounts on macOS and Windows, and keep AI Settings Automatic processing controls locked safely while unsaved connection edits or consent updates are pending.",
      "Clear loading spinners in Templates, Inbox Rules, Scheduled Mail, and Reader views, isolate Timeline Case lists across accounts and restore cancelled forms on reopen, cancel orphaned translation windows cleanly, preserve Agent and Brain statuses after closing Settings, and guard busy dialogs against accidental Escape dismissal.",
    ],
    "2.3.8": [
      "Harden security and reliability across mail, calendar, attachments, updater, secrets, search, and AI: block legacy DPAPI credential resurrection with tombstones, fail closed on updater pre-swap cleanup and Google OAuth loading, enforce loopback TLS, Graph UTC all-day dates, O365 scope guards, strict IMAP FETCH/Sieve/MIME/RFC 2231/RFC 6532 parsing, UTF-16-safe search prefixes and ZIP names, recipient header-injection guards, and quoted-@ spam-block rules.",
      "Replace quote fold accordions with always-expanded Thunderbird-style colored quote bars across HTML and plain-text messages, and speed up Reader translation and Timeline AI analysis with bounded parallel translation, an in-memory translation cache, incremental delta updates, and parallelized extraction and map-reduce.",
      "Fill recent message bodies continuously in the background when idle while yielding immediately to foreground reading, sending, and search, upgrade Automatic processing in Settings to a grouped card with a segmented toggle, and add a direct Open AI Settings jump from Agent that refreshes automatically when Settings closes.",
      "Deliver smoother micro-motion across dialogs, menus, lists, and shell transitions with reduced-motion support, and center loading spinners consistently inside empty panels, folds, previews, and scroll views.",
    ],
    "2.3.7": [
      "Clean up sent Gmail and IMAP remote drafts, filter inline cid: images from attachment lists while preserving complete attachment metadata on resync, guard OAuth2/Gmail/Graph accounts against password-setup overwrites and invalid folder moves, enforce checked date math and warm-sync checks, clean up attachment, ZIP, and blocked-sender rows on account removal, and verify destination membership with preserved transfer receipts before remote deletion.",
      "Prefetch remote attachments for forwards and reopened drafts with attachment_bytes hydration, improve Outbox failure recovery and scheduled-draft reuse without duplicates, harden attachment save-retry flows, EML multipart/RFC 2047/256-attachment parsing, and Unicode-safe ZIP entry names, isolate Reader translation sessions with clean cancelled states, and sanitize saved archive/ZIP filenames.",
      "Scope AI assistant chat queries to the selected account with checked Sunday/cron stepping, bound Bot server reply payloads cleanly within 128 KiB with truncation markers, and manage Timeline AI manifests with idle LRU eviction and multi-account source lookups.",
      "Deliver Gmail folder/child-label renaming and All-Accounts Snooze expiry refresh, fix Compose clipboard image paste, full-dialog drag-and-drop, file-picker Escape handling, Reply All address splitting, and standalone Draft sync, protect Trash against selection/delete shortcuts, add undo confirmation timer pausing, refine virtual folder badges, sidebar context menus, Reader link/find focus, and disable disallowed shortcuts in Compose/dialogs.",
    ],
    "2.3.6": [
      "Harden IMAP, SMTP, OAuth, Sieve, DKIM, CJK full-text search, mail-journal recovery, and Calendar OAuth handling: reject malformed sender or control characters, encode Modified UTF-7 mailbox names, tighten FETCH and IDLE parsing, fix RFC 8058 non-UTF-8 DKIM canonicalization, improve CJK search tokens, and wrap Calendar OAuth connects and batch state changes atomically.",
      "Support full 25 MiB Compose attachments over native macOS and Windows bridges via chunked base64 payload encoding and aligned 38 MB bridge limits, verify per-account attachment ownership when preparing drafts, improve Reply-All multi-address parsing and scheduled recovery validation, isolate detached Reader windows, enforce OS Save dialogs for Timeline exports, and harden ZIP/EML/DPAPI/shell file safety.",
      "Strengthen HTML/CSS email sanitization, preserve Compose quote-comparison focus and spreadsheet cell unwrapping, improve Reader find/link visibility checks, eliminate stale Timeline, AI Setup, Compose picker, settings, checklist, and translation-stream races, and encode Receipt PDF subjects accurately.",
      "Fix the Sync/Fetch dropdown stacking order and narrow-pane alignment so it never overlaps the View layout menu, display immediate email-open loading spinners in the message list and Reader, decouple Brain Refresh spinners from form locks, and refine tactile spring animations for buttons, dialogs, and popovers with reduced-motion support.",
    ],
    "2.3.5": [
      "Enable full ChatGPT OAuth sign-in with PKCE, JWKS token verification, single-flight token refresh, sign-out revocation, model catalog listing, and live Responses streaming, while keeping saved AI settings prioritized over MORROW_AI_* environment overrides.",
      "Scope Timeline AI progress events directly to the originating window and upgrade Timeline PDF export to multi-page UTF-8 output with system font subsetting for CJK text and emoji.",
      "Keep Gmail and IMAP draft saves updated in place with draft Bcc preservation and strict attachment validation, emit standard RFC 2231 non-ASCII attachment filenames, verify complete IMAP body downloads before caching, and recover cleanly from outgoing OAuth 401 refreshes, SMTP AUTH continuations, and permanent 5xx send rejections.",
      "Improve bot draft proposal pruning, AI mailbox folder filtering, and float JSON-RPC cancellation, quote RFC 5322 special characters in recipient suggestions, harden Spam & Block dialog state and error reporting, sanitize Windows external attachment open names while failing closed on invalid paths, and stabilize macOS automated smoke tests under CI contention.",
    ],
    "2.3.4": [
      "Enable full ChatGPT OAuth sign-in with PKCE, JWKS token verification, single-flight token refresh, sign-out revocation, model catalog listing, and live Responses streaming, while keeping saved AI settings prioritized over MORROW_AI_* environment overrides.",
      "Scope Timeline AI progress events directly to the originating window and upgrade Timeline PDF export to multi-page UTF-8 output with system font subsetting for CJK text and emoji.",
      "Keep Gmail and IMAP draft saves updated in place with draft Bcc preservation and strict attachment validation, emit standard RFC 2231 non-ASCII attachment filenames, verify complete IMAP body downloads before caching, and recover cleanly from outgoing OAuth 401 refreshes, SMTP AUTH continuations, and permanent 5xx send rejections.",
      "Improve bot draft proposal pruning, AI mailbox folder filtering, and float JSON-RPC cancellation, quote RFC 5322 special characters in recipient suggestions, harden Spam & Block dialog state and error reporting, and sanitize Windows external attachment open names while failing closed on invalid paths.",
    ],
    "2.3.3": [
      "Harden IMAP and Gmail sync, OAuth refresh coordination, autoconfig redirect safety, and durable Outbox journaling, while repairing full-text search catch-up, sorted search relevance, DST cron scheduling, MBOX/MIME parsing, and cross-mailbox transfer reliability.",
      "Deliver native Windows file save/open and unsubscribe confirmation dialogs, allow remote email images under strict Windows reader policies, fix macOS link alerts and local IPv6 AI detection, and clear orphaned recipient, search, attachment, and checklist data when removing an account.",
      "Eliminate dialog close-and-reopen races, detached reader-panel leaks, receipt PDF Escape handling issues, Drafts Resume toolbar placement, Features view refresh, compose find styling, RFC 5322 recipient parsing, and large IPC payload limits.",
    ],
    "2.3.2": [
      "Harden IMAP folder sync, MIME boundary parsing, and cross-mailbox Move to Gmail, persist Gmail unsubscribe headers on non-Inbox copies, and guard non-ASCII date and protocol parsing.",
      "Restore permanently deleted messages if remote settlement fails, clear reconciled delete locks and legacy Gmail migration blockers after confirmed syncs, and keep pending read and star changes synchronized in Unread and Starred views.",
      "Strengthen macOS update rollback lock cleanup, Windows installer file-lock waits, Windows live-profile persistence, HTML/CSS template sanitization, and high-volume IPC payload limits.",
    ],
    "2.3.1": [
      "Introduce a macOS single-master-key Keychain vault with profile-local AES-256-GCM credential storage and one-way legacy Keychain migration so future ad-hoc updates prompt at most once per launch.",
      "Stabilize concurrent SQLite rollback -journal unlink handling while keeping fail-closed symlink and multi-hardlink protections intact.",
    ],
    "2.3.0": [
      "Ship the zero-Node native Bot / MCP server (morrow-mcp-native) with an on-demand 127.0.0.1:47831 listener, 14 operations with rate budgets, idempotent receipts, audit logging, and dual-mode Settings UI.",
      "Deliver native macOS and Windows auto-updates with RFC 1951 DEFLATE decompression, Gatekeeper preflight, macOS .app atomic swap with 20s automatic rollback, and Windows NSIS exit hooks with SHA-512 latest.yml verification.",
      "Accelerate macOS cold startup with deferred schema maintenance and covering partial indexes, hide the main window to the Dock on Cmd+W (exiting Full Screen cleanly) while keeping Cmd+Q quit, and preserve quoted HTML with faster Reply / Reply All compose loading.",
      "Make mark-read, star, archive, and trash actions instant and local-first with background remote settlement, and fix Gmail API OAuth reconnect when pending mail actions exist.",
    ],
    "2.2.0": [
      "Deliver native desktop upgrades across macOS and Windows: cascaded secondary windows, Cmd+P printing and HTML-to-PDF receipts, native file and save dialogs, persistent WebKit storage, single-instance locking, and accessible modal dialogs.",
      "Add live AI draft streaming, email summarization, and multi-window translation with cancellation, ChatGPT OAuth credential alignment, automatic SecretStore migration for legacy ai.json keys, Email Brain refresh completion, and smart Compose recipient paste and chip drag-and-drop.",
      "Download and preview attachments (.csv, .tsv, .zip) on demand, display inline IMAP cid: images on initial sync, confirm one-click List-Unsubscribe with DKIM checks, and search CJK messages accurately alongside Snoozed and Local Folders actions.",
      "Validate multi-recipient SMTP addresses, auto-create and upgrade live 17-table mail.sqlite storage idempotently, align secondary Reader/Compose/Translate windows, and polish the default 5-column layout, Settings overflow, and atomic Debug Log export.",
    ],
    "2.1.5": [
      "Add lightweight background sync with IMAP IDLE and native new-mail notifications, incremental Gmail and IMAP synchronization with on-demand full message bodies, full 14-channel remote mailbox settlement, RFC 2047/2231 MIME attachments, scheduled-send execution, and Compose Attach from Inbox.",
      "Compact the top mail shell and align pane headers, and add Mark as Spam, Block Sender confirmation, and Blocked Senders management with live IMAP moves and inbox rules.",
      "Fix Reply and Reply All sender identity, Cc, and alias resolution, preserve email HTML styles and cid: inline images, automatically heal metadata-only v2.1.4 cached messages, and fix text color and highlight selection plus standalone New Mail window boot.",
      "Accelerate large 10k-message mailboxes and background sync with startup SQLite composite indexes, batched cache queries, fast/slow IPC lane separation, and coalesced list reloads.",
    ],
    "2.1.4": [
      "Add local Favorites folder pinning above All Account Mail, batch pasted-recipient review before adding to To/Cc/Bcc in Compose, and quick title/location search within the loaded Calendar month.",
      "Deliver cross-mailbox copy and move across Gmail, IMAP, and Local Folders with sticky Move/Copy selection, external TLS IMAP transport, RFC 6851 UID MOVE, and single-label Gmail unlabeling without trashing All Mail.",
      "Restore mailbox account metadata, folder counts, virtual folders, native IMAP CREATE/RENAME, and isolated Gmail label sync and modification.",
    ],
    "2.1.3": [
      "Significantly speed up local mail search, filtering, and recipient autocomplete with async SQLite query cancellation, incremental full-text search catch-up, match previews, and accelerated Sender History, Local Folders, Timeline, and Agent contact lookups.",
      "Keep sidebar folder and label filtering, picker dialogs, mail-list paging, and Reader, Compose, and PDF text find smooth without unnecessary background refreshes.",
      "Restore recipient names (To, Cc, Bcc) and starred states in mail list rows, and restore standard macOS App, File, Edit, and Window menu shortcuts (Cmd+C/X/V/A/Z/Shift+Z/W/M/H/Q).",
    ],
    "2.1.2": [
      "Automatically keep existing macOS and Windows legacy morrow-mail profile directories in place when upgrading from v1.0.x, preserving existing mailboxes and account configurations without copying large data folders.",
      "Safely settle unsettled MORROWJ1 mail journals and disposable live/temp sidecar files into mail.sqlite in bounded batches on startup before opening mailbox reads, failing closed on corruption without crashing the app.",
    ],
    "2.1.1": [
      "First public 2.1.x release: speed up app startup, mail sync, and message list paging with cached database connections, pooled HTTP sessions, and parallel boot initialization.",
      "Keep macOS and Windows scrolling and interactions responsive by moving slower background, network, and AI tasks off the UI thread and loading subwindow scripts by role.",
      "Persist the private WebView2 profile on Windows, defer PDF preview rendering until needed, remove legacy Electron runtime dependencies, and resolve macOS Rust license notice packaging.",
    ],
    "2.1.0": [
      "Speed up app startup, mail sync, and message list paging with cached database connections, pooled HTTP sessions, and parallel boot initialization.",
      "Keep macOS and Windows scrolling and interactions responsive by moving slower background, network, and AI tasks off the UI thread and loading subwindow scripts by role.",
      "Persist the private WebView2 profile on Windows, defer PDF preview rendering until needed, and remove legacy Electron runtime dependencies.",
    ],
    "2.0.0": [
      "Switch the default desktop app on macOS ARM64 and Windows x64 to the native Rust runtime using system WebKit and WebView2.",
      "Store mailbox secrets natively via macOS Keychain and Windows DPAPI, alongside the native local MCP adapter and updated installer packages.",
    ],
    "1.0.11": [
      "Save reusable email content on the Templates page and insert it when composing a message.",
    ],
    "1.0.10": [
      "Reply to everyone in one click with Reply All beside Reply in the Reader.",
      "Open Reader View to find files from the downloaded conversation.",
    ],
    "1.0.9": [
      "Fixed a startup error in 1.0.8. The Inbox opens again and Copy as Table remains available.",
    ],
    "1.0.8": [
      "Set private reminders on incoming mail and review locally downloaded replies to a sent message.",
      "Jump to an earlier message in a downloaded conversation and browse attachments across that conversation from the Reader.",
      "Use compact Inbox filters and a shorter Reader toolbar to leave more space for mail.",
      "Copy selected mail rows as a table and review spreadsheet cells before inserting them as a table in Compose.",
      "See which subject, address or message passage matched a local search.",
      "Preview downloaded CSV and TSV files as tables and browse a ZIP attachment’s directory in the Reader.",
    ],
    "1.0.7": [
      "Search downloaded mail by date or folder, filter by an exact To or Cc address or by files, save a search, and jump to a result in its folder.",
      "Move mail to a recent confirmed folder, jump to the next unread message, or keep Inbox and Unread messages unread when you open them from the list.",
      "Find text in the Reader, fold quoted history, inspect links and reply routes, adjust reading width and contrast, and keep your place while a message refreshes.",
      "Browse images with zoom, navigate PDFs, preview attached emails, and retry failed attachment saves after reviewing the destination.",
      "Move recipients between To, Cc and Bcc, reuse or compare saved drafts, clean up pasted text, and verify recipients and named files in Preview Send. Schedule a send in a named time zone.",
      "Go straight to a calendar date and check for overlapping appointments. Import EML files or export selected local messages to an MBOX archive.",
    ],
    "1.0.6": [
      "Email bodies keep the same layout across Reader, Peek, Preview Send, Outbox, and other read-only views. Formatted messages and delivery reports use a white page with dark text in both themes.",
      "Reopening a Compose draft preserves its formatting, editable quotes, and signatures, even when a mail provider rearranges the saved HTML.",
    ],
    "1.0.5": [
      "Preview Send and outgoing HTML preserve the line breaks, spaces, fonts, and list spacing you see in Compose.",
      "Rich reply quotes keep their white background and visible border in Preview Send and outgoing HTML.",
    ],
    "1.0.4": [
      "The Date column shows the time for today's mail and the date for older mail. Hover to see the full timestamp.",
      "Click the Star column to star a message without opening it. Use the Starred filter in one account or All Account Mail, which also includes Sent and Drafts across accounts.",
      "Morrow initializes faster and spends less time recovering local mail changes at startup. Later mail pages and local search results load more efficiently, and selecting messages or resizing columns is smoother.",
    ],
    "1.0.2": [
      "Timeline shows which account it uses and avoids sending exact repeated reply history again when that saves input or requests.",
      "In Compose, find and replace draft text, or right-click selected text you wrote to review and edit a translation before applying it.",
      "From the reader, create a private checklist or open an editable calendar event draft. Nothing is sent or saved to the calendar automatically.",
      "Save a received attachment under a name you choose. Preview Send points out named attachments that are missing, and PDF previews use a roomier A4-style window.",
      "In the reader, use right-click to quote selected text, copy a local message link, or check a selected time in your local timezone.",
    ],
    "1.0.1": [
      "On Windows, the main window can no longer be resized down to just its title bar through normal window controls.",
    ],
    "1.0.0": [
      "Copy a local link from the message reader to reopen the original email later in the same Morrow profile.",
      "Add two available times from your checked calendars to a reply. Quote a selected passage or check a selected timestamp in your local time.",
      "Set a follow-up reminder on a sent message when you are waiting for a reply.",
      "Save selected attachments from several messages to one folder. Forward selected Local Folders messages together as original email attachments.",
    ],
    "0.4.20": [
      "Compare two PDF quotes side by side in separate message windows. Preview a PDF you just attached before saving the draft.",
      "Find downloaded drafts by recipient across pages. When the recipient column is hidden, preview the recipients directly in the draft list.",
      "Format selected text in Compose and undo your edits. Clearing the toolbar search restores the current message list.",
      "When one mail action is left to undo, the confirmation shows the sender and subject of the affected message.",
      "Native mail notifications filter invisible control characters and discard stale IMAP alerts after an account change.",
    ],
    "0.4.19": [
      "Mailing-list unsubscribe handles more valid headers, and plain-text mail keeps line breaks and table cells separate.",
      "Mail automation prevents duplicate sends on retries, and cross-mailbox transfers preserve recovery options after failures.",
      "Canceling an update or staying in the app after an unsuccessful quit keeps notifications and scheduled digests running.",
      "Windows reopen in usable positions after display changes. Interrupted MBOX imports keep saved progress, and queued attachment transfers cancel promptly.",
    ],
    "0.4.18": [
      "Large Case Timelines can export compact JSON when formatted output exceeds the size limit, print long reports to PDF without repeating the same recipient list on every item, and reuse exact quoted history from HTML replies.",
      "Settings → AI and AI Setup make Continue with ChatGPT easier to find, preserve newer API model settings across open windows, and clear stale fetched model lists when you change the API endpoint.",
      "The message reader keeps independent HTML sections available instead of hiding them behind plain-text fallbacks, and Unread and filtered virtual views such as Starred stay complete and up to date as you read or edit drafts.",
      "Widening a wide responsive mail column no longer shrinks it, and failed column-width saves stay reported after a canceled resize.",
      "Editing an earlier recipient in Compose To, Cc, or Bcc autocompletes only that address and dismisses suggestions when you move to another field.",
      "Calendar month view keeps overnight events visible across midnight clock changes.",
    ],
    "0.4.17": [
      "If an Outbox message fails before it is sent, you can recover it from Drafts even if the compose window cannot reopen. If the draft cannot be saved, the message stays in Scheduled mail.",
      "Marking an already-read message as read in Agent leaves it read. Undo is available for messages that actually changed, and batch results identify messages the Agent did not attempt.",
      "Editing only the start or end time of a calendar event preserves the other time, including its seconds.",
      "Case Timeline reserves an AI call for the overview and flags selections that are too large before generation starts.",
    ],
    "0.4.16": [
      "When a long Timeline contains repeated reply history, Morrow can avoid sending an exact quote twice. Review the excluded repeats before generating; the original mail and separate reply entries are kept.",
      "Sync body activity can open a recently affected message directly. Review available text and choose Retry download in the reader.",
    ],
    "0.4.15": [
      "Reply and Reply All open in a roomier compose window that fits the display. The editor uses more space, the stacked original preview stays compact, and Send, Save draft and Close remain visible.",
      "Google Groups messages no longer show a mailing-list unsubscribe banner. Leave Google Group remains available in the message actions menu and opens a reviewed draft instead of sending automatically.",
    ],
    "0.4.14": [
      "Batch mail actions distinguish an unknown result from a confirmed failure, and Agent Todos keeps Undo when an early confirmation verifies a reversible read change.",
      "Agent → Todos puts pending decisions first, with the mailbox, a reason and an explicit due date when available. Recognized this time applies only to that message in the current window; Not me keeps it pending.",
      "Select messages across mailboxes to mark them read or review an archive of exactly those messages. See each result separately and use Undo only when a confirmed change can be reversed.",
      "Agent safety review groups messages by urgency and can preview which cached messages match a proposed rule without enabling it. The local MCP adapter supports bounded mark-read and archive batches within an already authorized mailbox.",
    ],
    "0.4.13": [
      "The mail list shows Today and Yesterday using your device’s local calendar. Older messages keep your chosen date format.",
      "Editable HTML quotes in fresh replies use the original preview’s table, image and spacing defaults. Remote resources remain blocked in the editable quote.",
      "Settings → AI shows permission status and keeps detailed choices under Manage permissions. Existing grants and approval requirements are unchanged.",
    ],
    "0.4.12": [
      "Resize Date, Time, Recipient, Sender and Subject using their right-edge handles or the keyboard. Widths are remembered independently of column order and visibility; double-click a handle or press Delete to restore its responsive default.",
      "Fresh Reply and Reply All preserve supported HTML formatting in editable quotes from the original and available earlier cached messages, including tables, lists, links and embedded raster images. Plain text is used when usable HTML is unavailable; remote images and active content stay blocked.",
      "Edited or deleted quotes remain authoritative when saving, previewing, sending or scheduling. Late history, signature changes and AI writing preserve your quote edits; Forward and saved-draft recovery behavior are unchanged.",
    ],
    "0.4.11": [
      "Mailing-list messages can offer a reviewed Unsubscribe action. Supported RFC 8058 requests verify the original message and DKIM-covered headers before a credential-free HTTPS request; other messages offer a reviewed website or editable email. Accepted requests are not proof of removal.",
      "One-click verification streams complete IMAP originals up to 64 MiB; Gmail originals retain a 35 MiB decoded limit. Older cached messages need an explicit Reload to obtain unsubscribe headers. No unsubscribe happens merely by opening or syncing mail.",
      "PDF previews expose extracted text to assistive technology, load long documents progressively, and offer Retry after page-rendering failures. Closing Preview stops remaining work, and canvas limits protect unusually large pages. Scanned PDFs have no OCR; in-preview text selection and links remain unavailable.",
    ],
    "0.4.10": [
      "Filter downloaded view matches sender, subject and preview across every downloaded message in the selected folder or view before paging. It keeps 200-message pages and accurate filtered totals; undownloaded server mail is not included.",
      "Reply and Reply All place the original and available earlier conversation text inside Message so you can edit or remove it. Save, Preview Send, Send and Schedule use your edited message without adding the original again. The separate history pane is reference only.",
      "Shift-click selects both endpoints and every visible message between the last clicked row and the new row, including checkbox clicks. Repeated Shift-clicks extend or shrink from the same anchor; ranges stay within the loaded page.",
    ],
    "0.4.9": [
      "The message list and reader use the same stored subject and snippet for server mail, without guessing another encoding. Pending local drafts keep their existing repair behavior.",
      "Typed chat runs a skill only for its exact name or id, optionally prefixed with run. Mentioning a skill inside a longer message stays a chat answer; explicit skill chips still run the selected skill.",
      "Incomplete Outlook calendar lists leave saved selections unchanged, matching Google. Saved calendar checks are restored in full, including selections beyond 100 calendars.",
      "Domain CC/BCC settings preserve commas inside quoted display names and reject invalid addresses before saving.",
    ],
    "0.4.8": [
      "Folders under each mailbox heading, including Inbox, Sent and Drafts, sit 14 pixels in from the account name. Nested folders keep their extra indent, and unread badges stay aligned on the right.",
      "When a Gmail message is valid non-ASCII UTF-8 but disagrees with its declared character set, Morrow reads the original message once instead of guessing. Received Gmail messages can use Reload message to replace an older cached body; a failed reload keeps that copy, and pending drafts are not replaced.",
      "Timeline counts included message text as UTF-8 bytes, up to 512,000 bytes, and reuses an exact repeated quotation only when that full text is already in the same AI request. The source review shows the planned size, and those counts clear when the selection, focus or account changes.",
    ],
    "0.4.7": [
      "Forward brings the original message’s attachments into the reviewed draft, with removable file chips. Failed attachment preparation keeps the forward closed for retry. Cancelled or stale downloads cannot change another compose window.",
      "Reply and Reply All keep your new text separate from a collapsible original-message history. Preview and outgoing mail retain the reviewed quoted content; hiding the history does not remove it from the message.",
    ],
    "0.4.6": [
      "Settings → Agent access / MCP connects compatible agents on this computer through a bundled local stdio adapter. Morrow must remain open; a separate Node.js 20+ runtime is required.",
      "MCP uses the existing mailbox and operation grants, budgets, revocation, audit and durable write receipts. Setup copies command arguments and a private token-file path, never the one-time secret, and does not configure clients or grant new access automatically.",
      "Existing HTTP API, CLI and Grok/Hermes proactive webhooks remain supported under the compatibility controls. MCP cancellation cannot recall a submitted operation, and uncertain writes are never retried automatically.",
    ],
    "0.4.5": [
      "Mailbox headings and folder rows share a consistent appearance across Gmail, Outlook, Yahoo, IMAP and Local Folders, while real folders keep their expansion hierarchy.",
      "Folders & Labels adds clearer mailbox switching and reviewed creation. Gmail label deletion requires confirm and offers 30 seconds to cancel before removal; unsafe folder deletion on other server transports stays unavailable.",
      "Unchanged AI data permissions survive updates. Thread Timeline and cross-thread Case remain separate opt-ins; new or expanded data uses still require approval.",
      "Suggested replies move into Write with AI. Its prompt supports multiple lines and vertical resizing; Enter inserts a line and Ctrl/Command+Enter generates. Selecting a suggestion does not generate or send.",
      "Compose's native right-click menu offers available spelling corrections and editing actions without AI. Suggestions depend on the platform and dictionaries; this is not grammar checking.",
      "Timeline gives clearer errors for invalid or incomplete AI replies, keeps retries bounded and preserves earlier saved timelines when generation fails.",
      "Mail-row menus add read, star and safe Trash actions plus a combined Copy/Move dialog that preserves Local Folders.",
      "Copy complete mail and attachments between supported Gmail and IMAP mailboxes after review. Full verification must pass before success, sources stay in place and uncertain uploads are never retried automatically.",
      "After verified Copy, Gmail API sources can move originals to Gmail Trash through a separate review and confirmation. Other server sources remain Copy-only for connected receiving mailboxes; Local Folders transfers keep their existing options.",
      "Date and Time are separate mail-list columns. Right-click a header or use Columns to hide or show Time; saved layouts, device timezone and full-timestamp sorting are preserved.",
    ],
    "0.4.4": [
      "Local Folders now has compact New local folder and Import MBOX icon buttons beside its heading, with tooltips, accessible names and visible keyboard focus.",
      "The buttons remain separate from expand/collapse and keep the existing review, cancellation and focus-return behavior. Opening them does not create a folder or start an import.",
    ],
    "0.4.3": [
      "Local Folders keeps complete original mail and attachments on this computer, even after an account is disconnected. Copy verifies saved bytes; Move then uses recoverable server Trash after review.",
      "Import MBOX reviews exported or stopped Thunderbird mailboxes, destination, format and duplicates. Stop, errors and restart keep committed local mail; continuing is an explicit action and original files stay unchanged.",
      "Case / client Timeline searches the current account's downloaded mail across threads. Choose Main / Background sources, review coverage and destination, then confirm before Generate. Cited suggestions still need human review.",
      "Settings → AI requires renewed manual data permission for the Case disclosure. Background permission stays separate. Independent To/Cc headers remain local evidence, while body text and optional focus can contain addresses.",
      "Selective local search and pending-body work use more efficient access paths. Background IMAP writes yield between durable batches; broad queries, a large message or a disk call can still pause the host.",
      "Local archive search applies consistent Unicode normalization and lowercasing. An explicit connected-account search scope stays selected, and local reader Trash follows the complete reviewed selection, including filter-hidden rows.",
      "Case mode can review a smaller selection when the initially opened thread exceeds its limits. MBOX import restores keyboard focus after completion rebuilds the sidebar.",
    ],
    "0.4.2": [
      "Summary presents one main point and up to six plain-language bullets. Longer or incomplete downloaded text gets an explicit coverage choice; Timeline shows request limits and supports reviewed retries.",
      "To Me filters downloaded mail by the owning mailbox’s primary address in To. Attachments start collapsed with the file count and Save as ZIP still visible; All Mail folder chips align with Inbox and Sent.",
      "Delete and Backspace act on the reviewed selected messages, including selected rows hidden by a filter. Independent readers keep their own target.",
      "Preview Send and Outbox display safe readable HTML while keeping recipient, subject and sending review intact. Fresh Reply/Forward subjects normalize recognized language prefixes; edited and saved subjects stay unchanged.",
      "Gmail repairs eligible historical Reply indicators during bounded normal sync. IMAP replies and forwards retain confirmed local evidence and attempt supported server flags after every intended recipient is accepted.",
      "Settings → Brain offers Daily, Weekly and Manual only refresh. Automatic attempts share one job and wait the configured interval after failure or restart; background AI data permission stays a separate opt-in.",
      "Mail handles quoted and continued charset parameters, discloses decoding uncertainty and offers safe text alternatives. Explicit Retry download can replace a complete server copy without silently discarding pending edits.",
      "Feature reads recover from expired authorization and temporary Google-client configuration errors while preserving separate mail, Calendar and Graph permissions.",
    ],
    "0.4.1": [
      "Compose settings add question-mark help for mailbox defaults and Preferred From. Refresh From addresses now sits beside Sender identities; AI privacy details open in a separate dialog.",
      "Timeline stays usable during routine account refreshes, shows correspondence in date order with source evidence, and exports a readable HTML file after review.",
      "Existing AI data permission needs a fresh manual choice for Timeline’s sender/date evidence and optional focus. Background use remains a separate opt-in.",
      "Scheduled and Out of Office open from the same sidebar row. Every mailbox has its own saved expansion choice, including Yahoo and custom IMAP; Collapse All only collapses folders.",
      "The setup guide adds Mail preferences for Undo send, default schedule delay and remote images. Each choice has its own Save button; skipping keeps saved settings.",
      "Gmail keeps confirmed reply and forward indicators through sync. Reply evidence may also come from already-downloaded Sent mail; ambiguous history stays unknown.",
    ],
    "0.4.0": [
      "Maintenance rebuild after synchronizing main and dev history. The application behavior and features remain the same as v0.3.25.",
    ],
    "0.3.25": [
      "Settings → Accounts opens on actionable account cards with each mailbox’s full identity, provider and connection status. Its settings appear immediately, with clear Add account and no-account guidance.",
      "Settings keeps its selected mailbox independent of Mail. Switching accounts preserves the Out of Office discard review, rejects stale permission results, and restores keyboard focus when an account is removed.",
      "Mailbox folder chips show one canonical name per enabled role, so Sent Items, Sent Mail and casing variants no longer appear as duplicate Sent chips.",
      "Expanded IMAP, Gmail and Outlook accounts share the same colorful sidebar icons for known folder roles, with a folder icon for custom folders.",
      "Chips stay in a fixed order for the selected mailbox. All Account Mail keeps Inbox, Outbox, Starred and Unread; cross-account Sent, Drafts, Trash, Junk and Archived chips stay unavailable.",
    ],
    "0.3.24": [
      "Timeline is one button beside Summary in the opened-message action bar. A sheet offers optional keywords and editable From/To/Cc/Reply-To contacts; only Generate starts AI on that message's downloaded thread.",
      "Message/Timeline tabs and duplicate Generate timeline entries are removed. Right, Bottom and Separate window layouts keep the reader intact.",
      "Cached reply and forward flags show as icons before the Subject instead of a separate list column. Column visibility, sort and keyboard reorder stay as before.",
      "Public JSON 1.0.0, Markdown and isolated PDF exports, consent, coverage limits and personal-information review are unchanged.",
    ],
    "0.3.23": [
      "Gmail API mail reads renew saved tokens per request and can retry one rejected read after renewal. Writes are never replayed; unconfirmed submissions remain for review. Legacy IMAP, Calendar and provider sign-in policies are unchanged.",
      "The reader adds a Timeline tab for reviewed selected messages, downloaded threads and downloaded search results. Only Generate starts AI; no mail is marked read, relabeled or sent.",
      "Save timelines locally and export reviewed Markdown, PDF or public JSON 1.0.0 files. Coverage, timestamp provenance and uncertainty remain visible; exports require personal-information review.",
      "AI data permission needs a fresh review for Timeline extraction. Existing users must approve the saved AI destination again; background permission remains a separate choice.",
      "Outlook sync checks tokens after mailbox queue waits and can silently renew a rejected OAuth login once before any mailbox operation. Writes are never replayed; genuine sign-in requirements remain."
    ],
    "0.3.22": [
      "Choose Right, Bottom or Separate window reading layouts from View. Mail list corners and Sync menu layering stay consistent across layouts.",
      "Mail lists show available reply and forward status, let you choose visible columns, and display Outbox recipients correctly. Keyboard reordering preserves hidden-column positions.",
      "Summary on the reader toolbar summarizes the downloaded message on demand using your configured AI and existing data permission. You can cancel or retry; incomplete content is identified.",
      "Separate window keyboard shortcuts follow the single selected message and its mailbox. Loading, failed or ambiguous selections cannot act on an old preview. Notification clicks open a visible reader.",
      "Out of Office makes the selected mailbox, status and reviewed controls clearer. Features and README describe the current mail, Agent, bot and CLI capabilities.",
    ],
    "0.3.21": [
      "New Inbox mail can show system notifications on Windows and macOS. Alerts are on by default with sender and content hidden; Settings → Mail & Sync controls alerts and previews.",
      "Saved connections retry temporary renewal and secure-storage failures instead of unnecessarily asking for sign-in. Renewed credentials must be saved before use.",
      "Proactive notify supports explicit native Hermes HMAC V2 authentication while preserving existing Bearer settings. HTTP acknowledgement does not verify agent completion.",
      "Updates keep checking after a cached Mac download. Installed Windows updates wait for final shutdown, and portable Windows copies use manual downloads.",
    ],
    "0.3.20": [
      "New users get a five-step setup guide for mailbox, calendar, sender name, signature and optional AI. Settings can reopen it and resume progress.",
      "Drag mail column headers to reorder them, or use Columns and keyboard controls. The saved layout is independent of sorting and can be reset.",
      "All Account Mail adds Starred and Unread views with downloaded-mail counts. The Inbox unread chip is removed; each mailbox keeps its unread counts.",
      "Allow sending responds correctly after the No expiry bot review. Cancel, Escape and failed creation retain the form for another review.",
      "Bots can separately request permission to archive, mark read or unread, and move one message to Trash. Permissions start off, stay limited to selected mailboxes, and never allow permanent deletion.",
      "Bot mail changes report pending and confirmed outcomes. Repeating a request ID observes its original result; unknown outcomes require review instead of automatic retry.",
    ],
    "0.3.19": [
      "Undo asks you to confirm the reviewed changes; Cancel or Escape keeps your selection without changing mail.",
      "Select all and Clear selection keep Undo Details open when using the mouse or keyboard.",
      "First-use Google setup appears after What's New or another startup dialog closes, without needing to restart; Later is still remembered.",
    ],
    "0.3.18": [
      "Mail lists show Date, Recipient, Sender and Subject columns; select a header to sort matching downloaded mail before paging.",
      "Your mail sort order is remembered on this device, and changing it returns to page one while keeping the reader open.",
      "New profiles without accounts or a Google client can import Desktop JSON or choose Later; Accounts keeps a visible import reminder.",
    ],
    "0.3.17": [
      "Save as ZIP stays more responsive during archive preparation, with progress and cancellation before saving.",
      "Attachment saves keep writes in order and check cancellation before opening an external application.",
      "Sidebars with many folders refresh more efficiently while retaining unread counts and selection.",
    ],
    "0.3.16": [
      "Residual mail journal and mailbox work stays bounded, with a scoped refresh cursor.",
      "Deleting a bot removes its webhook credential before its grant, and Settings shows storage-related delivery halts truthfully.",
      "Mark category as read reports Already read and stays disabled when the category has no unread mail.",
      "The Electron/Node security bump is not in this version.",
    ],
    "0.3.15": [
      "All Account Inbox shows the selected mailbox Out of Office status, including compact off state and Manage.",
      "Large-mailbox startup uses phased preparation with a body-metadata budget and size-scaled checkpoint policy.",
      "Local search projects metadata for large mailboxes, with scoped summary staging and keyset paging for unfiltered lists.",
      "The Electron/Node security bump is not in this version.",
    ],
    "0.3.14": [
      "Bot mail can use Hermes Agent, with optional cached-mail notifications when you opt in.",
      "Proactive bot work stops cleanly when a cursor or status write fails; schedule controls that stay hidden no longer block native form validation.",
      "Bulk Undo keeps the reader clear across epochs, and overnight scan keeps its cursor after a retain path.",
      "The Electron/Node security bump is not in this version.",
    ],
    "0.3.13": [
      "Features and Settings Support include GitHub Sponsors and Buy Me a Coffee links; sponsor destinations in Features are clickable.",
      "Undo, signature loading, Outbox, and overnight scan P2 fixes; Learned recoveries after a read failure no longer stick on a stale error.",
      "The Electron/Node security bump is not in this version.",
    ],
    "0.3.12": [
      "Mail sync and related work stay bounded: credential reads stay async, recipient aggregates use header deltas, sync batches yield, and invalidations stay scoped. Outbox summaries, coalesced reads, and body backfill keep Calendar, Agent, and UI retention.",
      "Folders and labels keep provider organize identity. Support-rail Open in Mail navigation is hardened.",
      "The All Account unread chip uses the primary-mailbox unread sum and stays fresh while you view Secondary or other folders. Bulk Archive and Trash run in non-blocking chunks with accumulated Undo and Details across batches. Agent navigation is cache-first: the overlay shows only on a cold load or Refresh. All Account Out of Office opens a mailbox chooser instead of silently picking one account.",
      "The Electron/Node security bump is not in this version.",
    ],
    "0.3.11": [
      "Compose Signatures is one Settings entry. The dialog lists Account default and each send-as or domain on the left, and edits that identity's signature on the right. An optional Edit signature link still opens the same dialog for the active From.",
      "The status chip and Undo Details keep the active session while restores finish, preserve scheduled-restore feedback, and keep focus and selection stable when the offer changes.",
      "Outbox Undo resumes a draft with its validated Agent todo intact. Outlook Calendar description compares use trimmed text on both sides; revision and if-match stay as before.",
      "The Electron/Node security bump is not in this version.",
    ],
    "0.3.10": [
      "Learned waits for matching completed read settlements before counting a pattern, keeps validated thread identity across triage refreshes, and refreshes already-open suggestion surfaces when a pattern is learned or deleted. Reply learning no longer depends on a Needs You todo target.",
      "Undo Details keeps pending rows, checkbox state, and focus while restores finish, and late restores do not affect a replacement Undo offer. The Bodies Sync tooltip keeps a hover bridge and keyboard scroll, and confirmed IMAP source-limit results show as Limited with No action needed.",
      "Uncertain Outbox deliveries stay durable and noneditable. Agent filing follows matching journal completion without overwriting newer store state. Bot Disable and Revoke keep their intent during probes. Compose ignores finished AI events and fences pending attachments; Brain keeps concurrent saved rules and Unicode facts; Calendar keeps original instants on non-time edits and exposes reauthorization after known auth failure.",
      "The Electron/Node security bump is not in this version.",
    ],
    "0.3.9": [
      "All Account Mail is a collapsible section. Choosing the header expands or collapses it and does not open a list. Inbox opens the same merged list and keeps the Unread chip. Gmail still uses cached All Mail; other accounts use Inbox. Outbox stays beside Inbox as the local undo queue.",
      "The open message shows its date and time on the From row, right-aligned, in the main reading pane and in a separate reader window. That text uses the reader's existing date and time format. Loading and download-error headers use the same row. To and Cc stay on the lines below.",
      "Agent Todos includes List and Card. List stays the default. Card shows the sender, subject, one Agent reason line, and Reply and Done. Hover, Tab focus, or a tap opens the same detail: a fuller summary, the classification reason, one thread line, and Reply, Done, and Dismiss. Escape or leaving the card dismisses it. The page header does not repeat that detail. Opening the detail does not open the message or complete the todo.",
      "Settings → General → Learned lists explicit moves among Needs You, FYI, and Other, repeated Mark as read or a successful reply for one sender or thread, and opened or dismissed suggestion labels. The same pattern is Learned after 3 times. The list is kept in agent-learning.json on this computer. Delete removes that pattern and its count, and an action that already started does not recreate it. Learned rows do not rewrite Brain categories, triage prompts, or mailbox rules, and they do not send mail, mark mail read, or complete a todo. A Learned category stays a hint until that message is moved.",
      "The Electron/Node security bump is not in this version.",
    ],
    "0.3.8": [
      "Opening an unread message in the Unread filter, or the All Account Mail Unread chip, may mark it read and keeps that one row until you open a different unread message. Opening a message that is already read, opening the held row again, or highlighting a row without opening it leaves the hold. Mark read on the held row from the row button leaves it listed. Mark unread clears the hold. Mark read on a row that is not held removes it. Multi-select Mark read removes every selected row, including the held row when it is selected. Leaving Unread, switching folder or account, searching, or turning the filter off clears the hold, and coming back does not restore it. Refresh and Sync keep the held row unless the message is gone. Other filters do not keep a read row this way.",
      "To, Cc, and Bcc suggest up to eight addresses already in synced mail on this computer, ranked by how recent and how often they appear. Arrow keys then Enter, or a click, inserts one. Enter without a highlighted suggestion still previews the send, and an address you type is kept. Suggestions do not read a contacts directory or add a provider scope.",
      "A successful Reply or Reply All completes only the Needs You todo recorded when that reply starts. Forward, a new message, a saved draft, a canceled compose, a failed send, and a queued or scheduled send leave that todo open until the send succeeds. Mark as read leaves it open. The Settings opt-in \"Mark as read also completes Agent todos\" is off by default. Mark read & done marks the message read and completes the todo. FYI and Other offer Mark category as read for the messages listed there, with Undo, and do not complete todos. Needs You has no Mark-all. Select rows, then Mark selected as read or Complete selected. The label says all only after every listed row is selected. Done and Dismiss stay on this computer.",
      "Agent learning, the Agent card view, nesting Outbox under All Account Mail, and the Electron security bump are not in this version.",
    ],
    "0.3.7": [
      "Send with an undo delay closes compose and keeps the message in Outbox under All Account Mail until that delay ends. The wait is 30 seconds unless a shorter one is set. Outbox is local and lists every mailbox. Undo cancels the send and reopens the draft. Opening a waiting message does not send it. When the delay ends, send works as before and the message leaves Outbox. A zero delay sends immediately and skips Outbox.",
      "A partial delivery receipt stays open for review and is not a normal Outbox close. Quitting with a message still in Outbox asks first. Quit anyway sends it the next time Morrow is open, and it can no longer be undone. Restart and install waits while Outbox still has a message.",
      "Hover or focus Sync to see body activity for each mailbox, separately from list sync. If a foreground download fails before any body is available, the reader shows Retry download and leaves the message unread. A server response without the requested message is a failed download. Partial cached content stays visible with a download warning and retry.",
      "Switching mailboxes keeps body formatting, links, and a signature you edited. Only an untouched automatic signature follows the new mailbox. Gmail label copies of one message appear once in a conversation. Gmail folder sync keeps saved page progress, lets an open message go ahead, and still fetches at most 20 messages per pass.",
      "Notes for Agent learning, todo completion, FYI/Other batch read, card view, and holding an opened unread row are proposed only. Those behaviors are not in this version.",
    ],
    "0.3.6": [
      "Settings → Compose opens on display names, Preferred From, and a Signatures shortcut. Domain CC/BCC, aliases, the alias mailbox, and the fallback CC domain stay in Advanced.",
      "Advanced stays collapsed until a saved CC rule, BCC rule, alias, or fallback domain exists. Preferred From and display-name overrides do not open it. Longer policy notes sit in How this works. Existing rules and storage are unchanged.",
      "Compose From lists authorized addresses for every connected mailbox, grouped by account. Reply and forward still start on the mailbox that received the message.",
      "Choosing another mailbox reloads that mailbox's send-as list, CC/BCC defaults, and signature domain. Draft save and send use the selected mailbox. If the reloaded context does not authorize the address, the switch is discarded and the original mailbox stays selected. An existing draft on the previous mailbox is left there. The same address on two mailboxes stays with the current mailbox.",
      "Bot mail.send still sends only for the granted account and an address that account authorizes.",
    ],
    "0.3.5": [
      "Settings → AI data permission names why Allow stays unavailable: a missing saved API key or model, or a ChatGPT connection, plan step, or model that is not ready. The Allow tooltip uses that reason while the saved connection is not ready. Saving a key or signing in is still not consent.",
      "Unsaved connection edits, a save in progress, and a pending permission read keep Allow unavailable and say why. Save & review connection saves without granting permission. Choose permission after reviewing the saved destination.",
      "Reopening Settings keeps unsaved connection edits and asks for a fresh permission choice. The material disclosure stays visible; secondary detail is in an accordion. Explicit AI actions and background use stay separate choices. A changed destination, model, or account still needs a new review. Revoke stops queued and active requests; data already delivered cannot be recalled.",
      "Gmail sync and body downloads space reads for each mailbox after full message gets, leaving headroom under Google's per-user quota. A folder pass still fetches at most 20 messages. Writes and sends are not delayed or retried.",
      "Quota pauses still honor Retry-After, capped at 15 minutes. The first two pauses stay 30 seconds when Google does not say how long; later pauses grow from 2 minutes up to 15 minutes. That spacing is per mailbox in this app. It is not shared across accounts or machines, and Morrow does not show remaining quota.",
    ],
    "0.3.4": [
      "Gmail sync failures after Google login name an allowlisted category when Google supplies evidence: quota or rate limit, missing permission, a disabled API, domain policy, or unknown. Raw provider bodies, URLs, tokens and mail content stay out of these messages.",
      "Gmail sync Debug records omit the mailbox address, folder name and folder id. The mail UI and sync activity still show that mailbox and folder.",
      "A parsed Gmail category decides rate pauses. Sign-in, permission and unknown results keep their existing paths even if the reason mentions rateLimitExceeded. Only a quota category uses the quota pause. Errors without a Gmail diagnostic still use the existing rate-limit check.",
      "This does not identify or fix the live HTTP 403 that can follow a successful Google login. OAuth scopes, saved grants, credential storage and write retries are unchanged.",
    ],
    "0.3.3": [
      "Continue with Google stays primary. New connections and Gmail OAuth reconnects keep the manual password form collapsed; manual-provider reconnects retain their settings.",
      "Legacy Gmail sign-in offers Review Gmail API migration. It opens the matching Accounts review without starting migration; a changed or removed mailbox cancels the shortcut safely.",
      "Personal Google Desktop client import is an optional Advanced setting. The bundled client remains the default when present unless explicitly overridden.",
      "Google grants stay bound to the Desktop client that issued them. Older unknown-client grants need one-time Gmail and separate Calendar reauthorization; cached mail and drafts stay.",
      "Enabling Out of Office or reconnecting Gmail preserves a usable current-client Calendar grant instead of replacing it with stale credentials.",
      "Mail and conversation views reuse downloaded content and batch updates during reading and sync. Account changes and newer results invalidate stale work without deleting cached mail or drafts.",
    ],
    "0.3.2": [
      "Settings → AI data permission can again show status, review Allow and Revoke instead of failing with Unsupported channel.",
      "Save a ready API or ChatGPT connection, review its destination/model/account and explicitly choose manual AI use. Background use stays a separate optional choice.",
      "Changed saved destinations, models or accounts still require fresh review. Revocation stops queued and active work but cannot recall data already delivered.",
      "Updating does not grant AI permission automatically. This patch leaves mail body downloads and performance policy unchanged.",
    ],
    "0.3.1": [
      "Provider drafts prepare all attachment files before editing. Failed or cancelled preparation keeps the original draft for retry, including inline images and the selected sender.",
      "Save, Send and Schedule wait for AI writing to finish or be cancelled. Confirmation uses the reviewed preview; changing content requires another preview.",
      "Gmail handles more mail charsets, including cp932, UTF-7 and ISO-2022-JP. Malformed MIME is isolated, and incomplete fallback content keeps a visible reader warning.",
      "Reply and Reply All honor Reply-To with self-address filtering and deduplication. Known local Sent copies, including narrowly recognized older bot aliases, avoid unnecessary header reads; unknown remote headers still need retrieval.",
      "Calendar type changes retain dates. An unchanged timed → all-day → timed round trip restores the original hours; edited all-day ranges keep the selected dates with 09:00/10:00 defaults.",
      "These fixes passed synthetic provider, MIME, SQLite and DOM checks. Native UI, real delivery and live AI/provider behavior remain unverified.",
    ],
    "0.3.0": [
      "Settings → Compose previews a Morrow-only sender name for each exact From address. Keep the Gmail default, set a local name, clear it for address-only sending, or reset it.",
      "Refreshing Gmail identities preserves local name overrides and manually configured aliases. Names change mail sent from Morrow, not Gmail settings or sending permissions.",
      "Drafts and scheduled mail retain their selected sender name and address. Resume and recovery preserve names with quotes, brackets and Unicode without switching an alias to primary.",
      "Unchanged legacy drafts still clean up after a confirmed queued send; genuine subsequent name, From or body edits remain saved. Providers or recipient contacts may affect the delivered display.",
      "Preview, Open and Save share attachment downloads and reuse complete files from a bounded in-memory cache while Morrow is open.",
      "Save and Save as ZIP ask for a location before downloading. Cancelling the picker does not start a provider read.",
      "Attachment transfers show request-specific progress and Cancel controls without locking unrelated mail actions. Received bytes appear when available; there is no invented percentage.",
      "Closing Preview or cancelling one request leaves another Save or Open running. The last consumer stops queued or active provider work; a completed write or external launch cannot be recalled.",
      "Cached files expire after five minutes and are checked against the current account, message and attachment. Files over 32 MiB are not retained; incoming and ZIP size limits still apply.",
      "There is no background attachment prefetch or persistent attachment cache. Native dialogs and live provider performance remain unverified.",
    ],
    "0.2.39": [
      "Google mail can use Gmail API with narrower requested mail permissions. Google Calendar asks for its own optional grant.",
      "Existing Google OAuth IMAP accounts keep their connection until you review Migrate Gmail to Gmail API in Accounts. Cached mail and local drafts stay.",
      "Requesting fewer Google permissions does not automatically revoke old broad grants. Accounts shows requested and actual saved permissions separately.",
      "Gmail Delete and old draft cleanup keep mail in Trash, including repeated Delete from Trash. Gmail's own Trash retention still applies.",
      "Repeated message opens keep the correct Gmail attachments; Trash/Undo, Archive and draft updates retain the correct mail copies.",
      "AI data permission now requires disclosure and explicit approval for the saved destination, model and account. Background AI has a separate choice; saving a key or signing in is not consent.",
      "Revoking AI data permission stops queued and active requests. Data already delivered to a provider cannot be recalled.",
      "Google project and verification prerequisites still apply. Native and live Google migration, refresh and Calendar coexistence remain unverified; see the release notes.",
    ],
    "0.2.38": [
      "AI settings offer ChatGPT account sign-in alongside API keys and custom endpoints, with account-specific models and explicit background-use consent.",
      "AI saves preserve newer edits, tests ignore outdated responses, and cancelling sign-in allows a fresh attempt after cancellation finishes.",
      "Mail's Bodies disclosure shows current body downloads and queue, pause, error and last-result details for each mailbox separately from list sync.",
      "IMAP socket timeouts use normal connection-error and retry handling instead of an uncaught-exception dialog; existing retry delays stay the same.",
    ],
    "0.2.37": [
      "Password reconnects keep saved login settings consistent and report recovery failures.",
      "Signature saves show progress, ignore repeated submits, and keep the correct editing target when responses arrive late.",
      "Mail list shortcuts stay on Mail and preserve focused pagination, Sync, Scheduled, and other controls.",
      "Calendar time edits preserve long or untitled event titles and read-only description previews.",
      "Closing a calendar editor does not cancel a submitted save. Confirmed saves refresh month data while preserving newer edits.",
      "Events spanning midnight appear on each overlapping local date, including daylight-saving changes.",
      "Calendar validation and save errors appear in the dialog, retain your input, and correctly identify invalid date ranges.",
    ],
    "0.2.36": [
      "Routine IPC diagnostics omit mail arguments, renderer text and URLs, keeping channel, count and error metadata. Other Debug entries can still contain account or folder context.",
      "Bot capability descriptions correctly report when send permission may contact providers. Features → CLI explains that receipts describe SMTP outcomes rather than network-call counts.",
    ],
    "0.2.35": [
      "Mail changes use confirmed message identities. Interrupted or partial deliveries retain drafts and delivery records for review instead of resending automatically.",
      "Removing a mailbox invalidates pending sync and reconnect work. Bot access also refuses disconnected-account cache and proposals.",
      "Calendar edits preserve long descriptions and reject stale event revisions.",
      "Attachment downloads use exact file selections, include cached draft files in ZIPs, and stop when a selected file changes or is missing.",
      "Features → CLI explains supported bot actions, Tailscale setup, and the send authorization and revocation boundary.",
    ],
    "0.2.34": [
      "Features lists off-hours body fill from midnight to 7:00 local time, and Inbox Automation Rules show example placeholders.",
      "Check more than one calendar in the left list. Month and agenda combine those events and keep each calendar's color.",
      "Conversation shows the local date and time on each turn and opens at the bottom. Mark as read on Todos keeps your place in the list.",
      "Yahoo Mail connects beside Google and Microsoft with an app password, and Yahoo and AOL sign-in no longer stalls. Other addresses fill in from known hosts, mail servers, Thunderbird autoconfig, then SRV.",
    ],
    "0.2.33": [
      "The folder list uses arrow keys, and Collapse All closes every open section.",
      "Opening your mailbox shows the Morrow Mail mark, then What's new after the mail list loads.",
      "About shows the copyright line and links to Privacy, Terms, the license, the source, and support.",
    ],
    "0.2.32": [
      "About & updates shows a red mark when an update is available or ready to install.",
      "Morrow checks for updates when you open it, and about once an hour while it stays open.",
      "After an update, What's new lists what changed in this version once your mail list has loaded.",
    ],
  };

  function clean(value) {
    return typeof value === "string" ? value.trim() : "";
  }

  function notesFor(version) {
    const items = NOTES[clean(version)];
    if (!Array.isArray(items)) return [];
    return items.filter((item) => typeof item === "string" && item.trim()).map((item) => item.trim());
  }

  function shouldOffer(input) {
    const version = clean(input && input.version);
    const seen = clean(input && input.seen);
    if (!input || input.listOk !== true || !version || version === seen) return false;
    return notesFor(version).length > 0;
  }

  return { notesFor, shouldOffer };
});
