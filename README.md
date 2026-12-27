# Morrow Mail

[![License: Apache 2.0-NC](https://img.shields.io/badge/License-Apache_2.0--NC-blue.svg)](LICENSE)
[![Website](https://img.shields.io/badge/Website-hwl--hk.com-193c34)](https://hwl-hk.com/en/morrow-mail)
[![GitHub Sponsors](https://img.shields.io/badge/Sponsors-Coke1120-ea4aaa)](https://github.com/sponsors/Coke1120)
[![Buy Me a Coffee](https://img.shields.io/badge/Buy%20Me%20a%20Coffee-coke1120-FFDD00)](https://buymeacoffee.com/coke1120)

Website: [https://hwl-hk.com/en/morrow-mail](https://hwl-hk.com/en/morrow-mail)

Support: [GitHub Sponsors](https://github.com/sponsors/Coke1120) · [Buy Me a Coffee](https://buymeacoffee.com/coke1120)

Morrow Mail is a source-available (Apache 2.0-NC), lightweight native Rust desktop email and calendar client for macOS and Windows. It uses native Rust shells backed by the operating system's own webview — **AppKit + WebKit** on macOS and **Microsoft Edge WebView2** on Windows — with **zero bundled Node.js, Electron, or Chromium runtime**. Connect your own mailboxes, read and send mail locally, manage calendars, and optionally use AI or MCP tools on your terms.

Download the desktop app from [GitHub Releases](https://github.com/Coke1120/Morrow-Mail/releases). Ordinary mail works without AI, Bot access, or MCP.

## v2.0.0 Native Rust Architecture & Highlights

Starting with **[v2.0.0](https://github.com/Coke1120/Morrow-Mail/releases/tag/v2.0.0)**, the default desktop runtime on macOS ARM64 and Windows x64 is the native Rust application (`rust/desktop-macos` and `rust/desktop-windows` over `rust/desktop-runtime` and domain crates), paired with the same local-first frontend in `renderer/` and the zero-Node native MCP adapter (`morrow-mcp-native`).

- **~15–16 MiB installers without Chromium/Node.js:** Release packages drop from full Electron/Chromium bundles to `15.83 MiB` on macOS ARM64 (`Morrow-Mail-arm64-mac.zip`), `14.75 MiB` for the Windows x64 NSIS installer (`Morrow-Mail-Setup.exe`), and `14.71 MiB` for the Windows x64 portable executable (`Morrow-Mail.exe`).
- **Measured lower memory & 100k+ mailbox scale:** Verified in dual-OS installed-default testing at **10,000** and **100,000** messages (`12/12` kernel SHA-256 parity digests across macOS ARM64 and Windows x64). At **100k messages**, packaged macOS ARM64 warm memory measured **108.48 MiB** (`2,648.92 ms`, vs **553.75 MiB** on Electron) and packaged Windows x64 warm memory measured **232.71 MiB** peak Job commit / **31.12 MiB** main working set (`5,491.47 ms`, vs **423.22 MiB** / **128.76 MiB** on Electron). See [cutover readiness & measurements](docs/adr/ADR-rust-cutover-readiness.md) and the [100k performance baseline](docs/performance/rust-874-baseline.md).
- **Native OS credential storage:** Mailbox secrets and OAuth tokens use native FFI to **macOS Keychain** (`SecItem*`) and **Windows DPAPI** (`CryptProtectData` / `CryptUnprotectData`), preserving compatibility with existing DPAPI v1/v2 profiles.
- **Atomic signed update staging & rollback:** `rust/updater-policy` stages updates with SHA-256 / Ed25519 cryptographic verification (macOS manifests and Windows updater `.sig` files with anti-replay protection) and `.morrow-update-*/journal.json` atomic swap and rollback recovery.
- **Zero-Node local MCP (`morrow-mcp-native`):** Packaged builds include the standalone native Rust MCP stdio adapter (`morrow-mcp-native`) forwarding to the opt-in loopback bridge without requiring Node.js on the user's machine.

## Features

The features below are shipped in **[v2.4.x](https://github.com/Coke1120/Morrow-Mail/releases)** (building on the **[v2.0.0](https://github.com/Coke1120/Morrow-Mail/releases/tag/v2.0.0)** native Rust cutover and subsequent releases through `v2.4.2`). Development happens on `dev`, so unreleased branch proposals should not be assumed available in an installed release. The app's **Features** page includes the capability catalog, **Shortcuts**, and **CLI** tabs.

### Mail, accounts, and calendar

| Feature | What it does |
| --- | --- |
| Multiple mailboxes | Connect Google, Microsoft, Yahoo, or other IMAP/SMTP accounts. New Google OAuth connections use Gmail API; Microsoft mail uses Outlook IMAP/SMTP. Yahoo uses an app password. Other providers offer server discovery and manual settings. |
| Combined & per-account views | **All Account Mail** brings downloaded mail together with Inbox, Sent, Drafts, Unread, and Starred views, displaying each message's mailbox and folder alongside Today/Yesterday date labels and a quick Star column. Per-account folders and unread counts remain available. |
| Local Folders & archives | Offline `local-folders.sqlite` archive with nested folders, offline reading/attachments, local flags, Copy/Move between connected accounts and Local Folders, **MBOX import** (`mboxrd`/`mboxo` with resumable checkpoints), **EML import**, and **MBOX export**. |
| Reading and organization | Conversation view, separate popout reader windows, **Reply All beside Reply**, **Next unread**, **Keep inbox unread** opt-in, **Find in message**, **quote folding**, link destination inspection, **conversation attachment browser**, **private local checklist**, **local message links (`morrow-message://`)**, **reviewed List-Unsubscribe** (RFC 8058 POST with DKIM check or manual fallback), recent move destinations, Copy rows as table, Archive, Trash, Snooze, Gmail labels, and bulk Undo. |
| Search and list layout | Toolbar search uses a local SQLite FTS5 full-text index of synced subject, sender, and body with date-range, recipient, and files-only filters, match highlights, and reveal-in-folder. Filter downloaded mail inline; sort by Date, Recipient, Sender, or Subject; resize/reorder columns; Shift-click range selection. |
| Compose and identities | Separate compose window with authorized From identities, local display names, signatures, CC/BCC defaults, **Reusable Mail Templates**, **Find & Replace**, inline AI translation of selected text, labelled links, drag/move recipients across To/Cc/Bcc, spreadsheet-paste table review, selected-passage quotes, forward Local Folders originals as `.eml` attachments, reuse saved draft wording, draft conflict comparison, **DSN redraft**, and **Preview Send** attachment/recipient/link checks. |
| Attachments | Image zoom/gallery preview, **PDF.js** page navigation, attached `.eml` preview, **CSV/TSV table preview**, **ZIP directory preview**, Open, Save, Save selected attachments across messages, Save as ZIP, reveal saved file, and retry clearly failed saves. |
| Undo Send, scheduling & follow-ups | Send waits in the local Outbox for an undo delay (normally 30 seconds). **Send later** supports named time zones with local-time and DST previews while Morrow is open; quitting with pending sends asks first. Set **Sent follow-up** and **private incoming follow-up** reminders. |
| Inbox rules and Out of Office | Manage Gmail filters and Outlook inbox rules with provider permission; other mailboxes use local rules on newly downloaded Inbox mail. Confirmed Out of Office changes use Gmail vacation settings, Microsoft automatic replies, or supported IMAP ManageSieve (`morrow-vacation`). |
| Calendar | Google Calendar and Microsoft Graph month/agenda views, multiple checked calendars, **Jump to date**, event create/edit/delete with **overlap warnings**, insert available slots from checked calendars into replies, and create an editable calendar draft from selected email text. |
| New-mail notifications & setup | Native Windows/macOS notifications for recent unread Inbox arrivals while Morrow is running, awake, and syncing (sender/content hidden by default). A resumable first-use guide covers mailbox, calendar, sender names, signatures, and optional AI; off-hours body fill runs 00:00–07:00 local time. |
| Appearance & cursor companion | Optional in-window chibi cursor companion (enabled by default with the Morrow Mail mascot) with 7 built-in presets, 0% CPU idle/sleep rest frames, Reduced Motion support, and custom animated GIF import (up to 512 KiB) under Settings → General → Appearance. |
| Updates and help | About & updates checks for releases and offers supported download/install flows. Features documents capabilities and shortcuts; Debug log offers a support-copy preview. Review diagnostic content before sharing it. |

Use **Continue with Google** for the default browser sign-in, using the bundled client when present. A personal Google Desktop client is optional under Settings → Accounts → Advanced; see the [personal-client guide](docs/bring-your-own-google-oauth.md). Existing Google OAuth IMAP accounts require a reviewed Gmail API migration. Google Calendar has a separate grant; Microsoft uses a separate Graph bundle for calendar, organize, Out of Office, and rules. Provider publishing, verification, and organization consent requirements still apply. See [OAuth setup and limitations](docs/OAUTH.md).

### Agent page and Email Brain

The **Agent** rail button opens a full page with Todos, Conversation, and Skills. It uses downloaded mail and the configured AI connection:

- **Triage and todos:** group recent inbox mail into editable Brain categories, including Needs You, FYI, and Other. Todos have List and Card views, summaries, message peeks, Reply, Done, and Dismiss. A successful Reply/Reply All completes its linked Needs You todo; marking mail read completes it only with the separate Settings opt-in or **Mark read & done**.
- **Conversation & Timeline:** ask about cached mail, request triage or a draft reply, and generate Thread Timeline or Case summaries across downloaded mail. Conversation and standing notes persist on this computer. AI replies open for review; you choose Send.
- **Built-in and custom skills:** Morning Brief, Catch Me Up, Organize Inbox, Plan My Week, Newsletter Digest, Brief This Person, and Meeting Prep. Install/remove catalog skills or write custom instructions, with optional person/calendar context and filing proposals. Organize proposals wait for Confirm before moving mail.
- **Skill schedules:** run on demand, at an interval, or on a five-field cron schedule; pause, resume, or remove a schedule while Morrow is open. Missed schedules coalesce into one run after reopening.
- **Email Brain:** review and refresh a mail-derived profile on a Daily, Weekly, or Manual cadence (identity, writing rules, categories, and skills). Settings → Learned lists repeated local category moves, read/reply patterns, and suggestion interactions. Learned patterns can be deleted and never independently send mail, move it, or rewrite mailbox rules.

AI requires a ready connection and explicit data permission. See [Brain skills and Agent behavior](docs/BRAIN_AGENT.md) and [AI data use](docs/AI_DATA_USE.md).

### Bot access and MCP (`morrow-mcp-native`)

**Settings → Agent access / MCP** (and Compatibility Bot access) connects local MCP clients, **Grok Bot**, or **Hermes Agent** to a scoped API. Access starts **off**. The listener binds to `127.0.0.1:47831`; another device needs separately configured private Tailscale Serve, an installation ID, and the bot's bearer credential. Saving a hostname does not install or configure Tailscale. Funnel access is unsupported.

- **Zero-Node native MCP stdio (`morrow-mcp-native`):** Packaged v2.0.0 builds bundle the standalone Rust `morrow-mcp-native` binary (`Contents/MacOS/morrow-mcp-native` inside `Morrow Mail.app` on macOS, or `morrow-mcp-native.exe` in the Windows install directory) with no Node.js runtime dependency. Settings → Agent access / MCP copies the ready-to-merge `mcpServers` stdio configuration for your installed build.
- **Source checkout MCP:** From a source checkout, run `node scripts/morrow-mcp.js --token-file /absolute/path/to/morrow-agent-token --installation '<installation-id-from-settings>'` (or `npm run mcp -- ...`).

Choose mailboxes and permissions per bot or agent. Expiry, credential rotation, revoke/delete, connection checks, setup prompts, and Activity receipts are available.

| Capability | Current behavior |
| --- | --- |
| Cached reads | List granted accounts, list/search downloaded mail, read permitted cached text, and inspect health. Reads do not fetch missing bodies or mark messages read. Attachment permission exposes cached metadata, not file bytes. |
| Proposals | Read structural Agent proposals and submit/list inert draft proposals. Open a proposal in compose to review and send it yourself; submitting a proposal does not save a provider draft or send mail. |
| Send mail | A separate, default-off `mail.send` grant allows immediate plain-text sends from the reviewed mailboxes and authorized identities. These sends do not wait for a desktop Send click. Rate limits and durable request receipts apply. |
| Mail changes | Separate, default-off Archive, read/unread, and Trash grants authorize `mail.archive`, `mail.mark_read`, and `mail.trash` for one identified cached message per request. Trash never permanently deletes mail. |
| Proactive notify | Separately opt in to scheduled cached-mail digests to a private loopback/Tailscale webhook while Morrow is open and awake. Choose Bearer webhook or native Hermes HMAC V2. Headers/snippets are the default; cached text needs body permission. Push does not run Morrow AI or send mail; the receiving bot decides what to do. |

Send and mail-change commands require a UUID request ID. Repeating the same ID and content observes the original receipt without submitting again. A queued mail change is not provider confirmation; unknown or partial outcomes require review. Revoke/disable blocks unsubmitted work but cannot recall a provider submission or webhook data already delivered.

See the [MCP guide](docs/MCP.md) and [Bot bridge guide](docs/BOT_BRIDGE.md) for setup, permissions, limits, receipts, Tailscale, and native Hermes routing. The [v1 contract](shared/bot-contract-v1.json) lists supported operations.

### CLI and API

The HTTP bridge CLI helper is **`scripts/morrow-bot-call.js`**, also available as **`npm run bot:call -- …`** from a source checkout (and `rust/bot-call` provides a Rust parity CLI). Features → CLI lists checkout commands, API capabilities, JSON examples, and Tailscale steps. There is no standalone installed `morrow` command.

With Morrow running and Agent/Bot access explicitly enabled, create `params.json` containing `{}` and use the installation ID from Settings:

```bash
npm run bot:call -- \
  --token-file /path/to/private/morrow-bot-token \
  --installation '<installation-id-from-settings>' \
  --operation bridge.describe \
  --params-file ./params.json
```

The token path and installation ID above are placeholders. Keep the one-time bot secret in a private credential file, restricted to your user (for example, mode `0600` on macOS). Use `--token-file`; never put the secret in a command argument, chat, or git. For another device, add the exact paired HTTPS `--endpoint` after completing the [Serve setup](docs/BOT_BRIDGE.md#tailscale-serve).

The helper calls `POST /api/bot/v1/call`. Supported operations include cached reads, health, proposals, `mail.send`, and the three mail-change commands above. It does not retry automatically. Full CLI examples and required params are in the [Bot bridge guide](docs/BOT_BRIDGE.md#call-the-api).

### Optional AI and data permission

In **Settings → AI**, choose **Sign in with ChatGPT** to use an eligible ChatGPT plan without an API key, or choose **API key / custom endpoint**. After browser sign-in, fetch available models, pick one, and select **Save AI**. Sign-in does not grant access to your mail; review **AI data permission** separately. AI Write, reply suggestions, translation, Brain analysis, Agent triage, and skills use that selected connection. Plan/provider limits apply; errors do not automatically switch to another billing path. See the [provider design](docs/adr/2026-10-25-chatgpt-model-provider.md).

Saving credentials or signing in does **not** grant AI data permission. Review the saved destination, model, account, and disclosed context in Settings → AI or AI Setup, then explicitly allow manual actions. Automatic profile refresh, page-open triage, compose-open suggestions, and scheduled skills need a separate background choice. AI can transfer mail, calendar, draft, profile, and conversation context to the selected service. Revoke stops queued/active requests but cannot recall delivered data. Bot webhook delivery has its own separate opt-in. See [AI data use and permission management](docs/AI_DATA_USE.md).

Mail passwords and OAuth tokens use **macOS Keychain** service `morrow-mail` or **Windows DPAPI** under `%LOCALAPPDATA%\morrow-mail`. ChatGPT credentials use OS-encrypted storage. API keys are stored in `ai.json` with restricted file permissions, without OS encryption; `MORROW_AI_API_KEY` / `XAI_API_KEY` can override the API-mode key. Mail cache, drafts, Brain data, and Agent history are local files; this does not imply they are all encrypted or that AI processing stays on this computer.

## Availability and current limits

- **Desktop downloads:** Windows x64 NSIS installer (`Morrow-Mail-Setup.exe`) and portable (`Morrow-Mail.exe`), and macOS ARM64 ZIP (`Morrow-Mail-arm64-mac.zip`). Windows builds remain unsigned (`SignPath` pending); macOS is ad hoc signed without Apple Developer ID or notarization. In-app update authentication does not provide OS execution trust. Portable Windows uses manual updates; older macOS updater versions can require a manual bridge installation. See [packaging](docs/PACKAGING.md), [signed updates](docs/SIGNED_UPDATES.md), and the [code signing policy](CODE_SIGNING_POLICY.md).
- **Validation limits:** Live real-account human OAuth consent with external providers, native macOS/Windows installed updater end-to-end transitions, and live Microsoft personal/work-account authorization remain unverified in automated testing; Microsoft onboarding still uses separate resource-specific consent steps. See [v2.0.0 release notes](https://github.com/Coke1120/Morrow-Mail/releases/tag/v2.0.0) and [cutover readiness](docs/adr/ADR-rust-cutover-readiness.md).
- **App must stay running:** scheduled sends, AI skill schedules, proactive bot notifications, sync, and native mail alerts have no closed-app background service.
- **Bot/CLI/MCP limits:** no mailbox draft create/edit/delete, attachment upload/download or file bytes, full-thread/reply-all/forward commands, arbitrary folder moves, permanent deletion, mailbox administration, or calendar API.
- **Cache/provider limits:** local views and search cover downloaded mail, not an entire remote mailbox. Rules stored locally need the app to process new Inbox mail. Sending aliases, calendar writes, server rules, and Out of Office depend on provider support and granted permissions. Remote images are enabled for new profiles; turn them off in Settings to block them until explicitly allowed per message.

## Roadmap and contribution priorities

> Planned work is tracked in the [roadmap](ROADMAP.md). It lists which open Issues are scheduled for the next pull requests, which are deferred, and why. Roadmap items are proposals, not shipped behavior.

### How Issues and PRs are selected

Morrow Mail is a lightweight, local-first desktop mail client. Issues and PRs are reviewed against these principles:

1. **Everyday value:** prefer tasks people do routinely while reading, finding, writing, or sending mail over occasional conveniences.
2. **Safety:** prefer changes that help prevent phishing, misdirected mail, or lost work, by making a risk visible before the user acts.
3. **Weight and performance:** do not bundle or download heavy OCR or LLM models or add resident background processes. Changes that add persistent schema, slow the mail list, search, or message-open paths, or grow `renderer/app.js` significantly need a clear benefit and before/after measurements.
4. **Reuse:** extend existing capabilities, such as the bundled PDF viewer, MIME parsing, or Preview Send checks, before adding a new subsystem.
5. **No duplication or fragmentation:** close Issues that are already implemented, with a link to the existing feature, and combine closely related Issues into one PR.

Contact-manager features, calendar planning beyond safe event editing, developer-only inspection tools, and features that duplicate what the operating system already does well are out of scope unless the product direction changes.

## Screenshots

![Morrow Mail demo inbox](docs/images/01-mailbox.png)

![Welcome message](docs/images/02-reader.png)

![About and updates](docs/images/03-about.png)

## Run and build from source

### Prerequisites

- **Rust & Cargo** toolchain (`aarch64-apple-darwin` on macOS with Xcode Command Line Tools; `x86_64-pc-windows-msvc` on Windows with MSVC Build Tools, plus NSIS for `dist:win`)
- **Node.js 20+** and `npm` (used for frontend asset bundling, source-checkout checks, and packaging scripts)

### Launch & verify

```bash
npm install
npm start
```

`npm start` (`scripts/start-rust.js`) builds and launches the native Rust desktop shell (`morrow-desktop-macos` on macOS or `morrow-desktop-windows` on Windows) serving the bundled first-party frontend in `renderer/`. See [independent UI](docs/INDEPENDENT_UI.md).

Run the repository checks and Rust cutover readiness audit with:

```bash
npm run check
node scripts/check-rust-cutover-readiness.cjs
```

### Package native builds

```bash
# macOS ARM64 (.app, ZIP, blockmap, latest-mac.yml -> dist/)
npm run dist:mac

# Windows x64 (NSIS setup, portable exe, blockmap, latest.yml -> dist/)
npm run dist:win
```

See [packaging and updater notes](docs/PACKAGING.md).

The package name is `morrow-mail`. Active native desktop and core modules live under `rust/` (46 Cargo manifests across desktop shells, storage/FTS, MIME/MBOX/ZIP, updater, credentials, and `morrow-mcp-native`), the first-party UI lives in `renderer/`, and shared specifications live in `shared/` (the former Electron `host/` runtime was retired after `v2.0.0`). Project guidance is in [AGENTS.md](AGENTS.md) and `.agents/skills/`. The old pre-Electron snapshot (`legacy.zip`) is archival only; see [LEGACY.md](LEGACY.md).

Source: [Coke1120/Morrow-Mail](https://github.com/Coke1120/Morrow-Mail). Downloads: [Releases](https://github.com/Coke1120/Morrow-Mail/releases). License: [Apache 2.0-NC](LICENSE). Copyright (c) 2026 Leo Ho / HWL-HK. [Code of Conduct](CODE_OF_CONDUCT.md).

The opening screen, What's new, and About & updates show the installed version,
GitHub source and license links. What's new appears once for each app version;
About & updates remains available from the sidebar.

Earlier releases and previously MIT- or Apache-2.0-licensed portions retain their
original terms and notices in [LICENSE-MIT](LICENSE-MIT) and
[LICENSE-APACHE-2.0](LICENSE-APACHE-2.0). Dependencies, bundled libraries, fonts and
other third-party material keep their own licenses; see [NOTICE](NOTICE) and
[third-party notices](THIRD_PARTY_NOTICES.md).

Commercial use is welcome. For tailor-made services, contact
[leo@hwl-hk.com](mailto:leo@hwl-hk.com).
