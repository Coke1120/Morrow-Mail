# Morrow Mail `v2.5` Social & Community Launch Kit (Local Drafts Only)

> **DO NOT AUTO-PUBLISH.** All drafts below are local review copy for the maintainer. Keep every claim anchored to measured receipts in [`docs/performance/rust-874-baseline.md`](../performance/rust-874-baseline.md) and [`docs/adr/ADR-rust-cutover-readiness.md`](../adr/ADR-rust-cutover-readiness.md), and always describe Morrow Mail accurately as **source-available (`Apache 2.0-NC`)** — never as OSI open source.

---

## 1. Show HN

### Title Options
- `Show HN: Morrow Mail – Native Rust email client (<V25_MAC_SIZE>, 108 MiB RAM at 100k msgs)`
- `Show HN: I replaced Electron with Rust + OS WebViews in a 100k-message mail client`

### Top-Level Maintainer Comment

Hi HN,

I built Morrow Mail (`https://github.com/Coke1120/Morrow-Mail`), a local-first desktop email and calendar client for macOS (ARM64) and Windows (x64). Starting with v2.0 and refined through v2.5, we replaced the entire Electron + Node.js host with native Rust shells backed by the OS webview (`AppKit/WKWebView` on macOS, `Edge WebView2` on Windows) while keeping the same strict-CSP first-party UI (`renderer/`).

A few concrete numbers from our dual-OS 10k/100k cutover receipts (`docs/adr/ADR-rust-cutover-readiness.md`):

- **Installer size (no bundled Chromium or Node.js):** `v2.0.0` cutover baseline measured `15.64 MiB` Gate A (`16,397,138` B) / `15.83 MiB` Release (`16,602,690` B) for the macOS ARM64 ZIP (`14.75 MiB` Windows x64 NSIS, `14.71 MiB` Portable); `v2.5` Release assets measure `<V25_MAC_SIZE>` (macOS ARM64 ZIP) and `<V25_WIN_SIZE>` (Windows x64 NSIS).
- **Memory at 100,000 cached messages:**
  - macOS ARM64 warm launch: `108.48 MiB` (`2,648.92 ms`) vs. `553.75 MiB` Electron process-tree baseline (`5.1x` lower).
  - Windows x64 warm launch: `31.12 MiB` main working set / `232.71 MiB` peak Job commit (`5,491.47 ms`) vs. `128.76 MiB` main WS / `423.22 MiB` Electron process-tree baseline (WebView2's summed working set is `553.73 MiB` because shared `msedge.dll` pages are counted per process).
- **Parity before cutover:** 12/12 kernel workloads (MBOX scan/framing, EML, MIME body/header, ZIP CRC-32, SQLite FTS5 search, `MORROWJ1` journal replay, timeline splitting, 283-invoke IPC census) matched exact SHA-256 digests between Node and Rust on both macOS and Windows at 10k and 100k scale.
- **Zero-Node local MCP (`morrow-mcp-native`):** Optional, default-off local stdio MCP binary bundled in the app. It forwards to a `127.0.0.1:47831` loopback bridge with per-mailbox scopes, `0600` no-follow token files, `untrusted_mail_data` labels, inert draft proposals, and separate default-off write grants with durable UUID `requestId` receipts. Ordinary email works with AI and MCP completely off.

Upfront trade-offs and limitations:
- **License:** Source-available under **Apache 2.0-NC** (`LicenseRef-Apache-2.0-NC`, commercial use welcome, excludes Anthropic per Section 10 — not OSI open source).
- **Code signing:** macOS builds are currently ad-hoc signed (with Ed25519 manifest authentication for updates) and Windows installers are unsigned pending SignPath approval (`CODE_SIGNING_POLICY.md`).
- **No background daemon:** Scheduled sends, sync, and optional proactive webhooks run only while the app is open.

Write-ups with full receipts and architecture notes:
- Cutting Electron for Rust + OS WebViews: `<BLOG_01_URL>`
- Zero-Node local MCP & cooperative SQLite FTS5 safety: `<BLOG_02_URL>`

Happy to answer questions about the WKWebView/WebView2 bridge, independent per-crate `Cargo.lock` layout, SQLite FTS5 cooperative repair, or the MCP security model.

---

## 2. `r/rust`

### Title
`Cutting Electron from a 100k-message desktop mail client: 44+ Rust crates, AppKit/WKWebView + Edge WebView2, ~15 MiB cutover installers, and 108 MiB RAM`

### Post Body

We finished retiring the Electron/Node `host/` runtime from **Morrow Mail** (a source-available `Apache 2.0-NC` desktop email + calendar client for macOS ARM64 and Windows x64) and wanted to share the Rust architecture and measured dual-OS numbers.

**Architecture choices that worked well:**

1. **Independent per-crate `Cargo.lock` layout (no root workspace):** We migrated incrementally across 44 Cargo manifests at the v2.0.0 cutover baseline (now 46 on `dev` after adding Phase 1 `rust/fs-guard` and `rust/storage-core`). Keeping per-crate lockfiles avoided feature unification across unrelated binaries (`morrow-mcp-native` vs. desktop launchers) and gave every crate a 1:1 differential test against the legacy JS implementation.
2. **`#![forbid(unsafe_code)]` everywhere except two audited single-file FFI seams:**
   - `rust/secrets-store/src/os_ffi.rs` (macOS Keychain `SecItem*` and Windows DPAPI `CryptProtectData`/`CryptUnprotectData`, replacing legacy `argv` secret passing).
   - `rust/desktop-windows/src/os_dialogs_ffi.rs` (`<= 280` lines, currently `278`, enforced by `MAX_WINDOWS_DIALOGS_FFI_LINES = 280`: STA-thread Win32 file/message dialogs plus Reader PDF menu, WebView2 PDF printing, and crash-handler hooks — `install_reader_pdf_menu`, `print_webview_to_pdf_bytes`, `attach_process_failed_handler`).
   - On macOS, AppKit/`WKWebView` lives in an isolated Objective-C child adapter (`rust/desktop-macos/src/webview.m`) communicating with the Rust runtime.
3. **Full bridge parity (`283` invokes, `27` events, `15/15/4` dedicated methods):** Kept the existing strict-CSP HTML/CSS/JS frontend untouched while moving storage, MIME/MBOX/ZIP, Ed25519 atomic updater (`updater-policy`), loopback HTTP bridge (`bot-server`), and zero-Node MCP stdio adapter (`morrow-mcp-native`) into Rust.
4. **Hardened filesystem & SQLite guards (`rust/fs-guard` + `rust/storage-core`):** Unified `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, `lstat`/`fstat` `(dev, ino)` equality, `nlink == 1`, Windows reparse-point checks, `SQLITE_OPEN_NOFOLLOW`, `SQLITE_DBCONFIG_DEFENSIVE`, and clean-shutdown WAL truncation back to `DELETE` (`[1, 1]` header).

**Measured dual-OS numbers (100,000 messages, 12/12 SHA-256 parity digests identical across macOS & Windows):**

- **macOS ARM64 (`v2.0.0` cutover baseline `Morrow-Mail-arm64-mac.zip`, `15.64 MiB` Gate A / `15.83 MiB` Release; `v2.5`: `<V25_MAC_SIZE>`):** `108.48 MiB` warm RAM (`2,648.92 ms`) vs. `553.75 MiB` Electron process-tree baseline.
- **Windows x64 (`v2.0.0` cutover baseline `Morrow-Mail-Setup.exe`, `14.75 MiB` / portable `14.71 MiB`; `v2.5`: `<V25_WIN_SIZE>`):** `31.12 MiB` main working set / `232.71 MiB` peak Job commit (`5,491.47 ms`) vs. `128.76 MiB` main WS / `423.22 MiB` Electron baseline.
- **100k kernel medians on Apple M4:** `sqlite-fts` `4.1 ms` / `3.27 MiB` (vs. `90.0 ms` / `46.34 MiB` in Node), `sqlite-search` (217 MiB DB, 9 queries) `638.3 ms` / `21.22 MiB` (vs. `918.9 ms` / `147.34 MiB`), `mbox-frame` `28.1 ms` / `24.86 MiB` (vs. `170.7 ms` / `245.69 MiB`), `zip-crc32` (96 MiB) `1.78 MiB` RSS (vs. `144.62 MiB`).

Repo: `https://github.com/Coke1120/Morrow-Mail` (source-available under `Apache 2.0-NC`, commercial use welcome).
Full cutover ledger & JSONL receipts: `docs/adr/ADR-rust-cutover-readiness.md` and `docs/adr/ADR-rust-baseline-parity.md`.

---

## 3. `r/macapps`

### Title
`Morrow Mail v2.5 – Native macOS ARM64 email & calendar client in Rust + WKWebView (<V25_MAC_SIZE> download, ~108 MiB RAM at 100k emails)`

### Post Body

Sharing **Morrow Mail v2.5**, a local-first macOS ARM64 (and Windows x64) email and calendar client built in native Rust on top of AppKit + `WKWebView` instead of Electron.

**Why it might interest folks here:**
- **Tiny footprint:** The `v2.5` macOS ARM64 ZIP is **`<V25_MAC_SIZE>`** (`v2.0.0` cutover baseline was `15.64 MiB` Gate A / `15.83 MiB` Release; `v2.4.6` was `22.19 MiB`) with zero bundled Chromium or Node.js. In our 100,000-message Apple Silicon test, warm memory measured **`108.48 MiB`** (down from `553.75 MiB` on our old Electron build).
- **Mac-native basics:** Native macOS Keychain storage (`SecItem*`), local SQLite FTS5 full-text search across downloaded mail, offline Local Folders with MBOX/EML import & export, PDF/image/CSV/ZIP attachment previews, Undo Send, Send Later, and Google Calendar / Microsoft Graph views.
- **No forced AI:** Ordinary mail and calendar work completely offline/locally with AI and MCP turned off. If you do want local agent tooling, it bundles a standalone zero-Node MCP binary (`morrow-mcp-native`) behind an opt-in `127.0.0.1` permission gate.

**Honest notes before installing:**
- **Ad-hoc signed on macOS:** Builds are currently ad-hoc signed without Apple Developer ID notarization (in-app updates verify Ed25519 manifests, but macOS Gatekeeper will require clearing quarantine or right-click Open — see `CODE_SIGNING_POLICY.md`).
- **License:** Free and **source-available (`Apache 2.0-NC`)**, commercial use welcome.

GitHub & Releases: `https://github.com/Coke1120/Morrow-Mail`
*(Attach `v2.5` Light/Dark Retina Hero screenshots once `V25-W5-B` lands.)*

---

## 4. `r/LocalLLaMA`

### Title
`Zero-Node local MCP for email (`morrow-mcp-native`): scoped 127.0.0.1 capability grants, untrusted-mail labels, and no bundled LLM`

### Post Body

A lot of email+AI tools either bundle bloated runtimes or ask for raw IMAP/OAuth credentials with zero guardrails against prompt injection. In **Morrow Mail** (a compact `<V25_MAC_SIZE>` / `<V25_WIN_SIZE>` native Rust desktop mail client for macOS & Windows — `15.83 MiB` macOS ZIP at the `v2.0.0` cutover baseline — source-available under `Apache 2.0-NC`), we took a different approach:

- **Zero bundled LLM & AI off by default:** Bring your own OpenAI-compatible API endpoint / local server or optional ChatGPT sign-in, or leave AI completely off. Saving an endpoint never grants mail access until you explicitly review and enable data permission.
- **Zero-Node local MCP stdio adapter (`morrow-mcp-native`):** Ships as a compiled Rust binary inside the app — no Node.js runtime needed. It accepts only `--token-file` (checked with `O_NOFOLLOW`, `nlink == 1`, owner UID, and `0600` mode) and `--installation <UUID>`. It never opens `mail.sqlite` or OS Keychain directly.
- **Scoped `127.0.0.1:47831` loopback bridge:** Off by default, rejects `Origin` headers, verifies SHA-256 grants in constant time, and scopes every bot to explicitly selected mailboxes.
- **Prompt-injection & mutation boundaries:**
  - Cached reads (`morrow_mail_list_cached`, `morrow_mail_search_cached`, `morrow_mail_get_cached`) never mark messages read, never fetch missing remote bodies, and never expose attachment file bytes.
  - Every mail response carries `"contentTrust": "untrusted_mail_data"`.
  - `morrow_draft_proposals_submit` is strictly inert — it queues a draft for you to review and click Send in Compose.
  - Direct `mail.send`, `mail.archive`, `mail.mark_read`, and `mail.trash` are each separate default-off grants requiring durable caller UUID `requestId`s (so timeouts never cause blind double-sends) and rate limits.

Docs & contract:
- Repo: `https://github.com/Coke1120/Morrow-Mail`
- MCP architecture & safety write-up: `<BLOG_02_URL>`
- JSON contract: `shared/bot-contract-v1.json`

---

## 5. X / Twitter Thread (6 Posts, each `<= 280` chars with t.co 23-char URLs)

**1/6**
We replaced Electron in Morrow Mail with native Rust + OS WebViews (WKWebView / WebView2).

At 100k emails:
• macOS warm RAM: 108.48 MiB (vs. 553.75 MiB Electron)
• v2.5: <V25_MAC_SIZE> Mac / <V25_WIN_SIZE> Win (v2.0 cutover: 15.83 MiB)

https://github.com/Coke1120/Morrow-Mail

> Media: Attach `v2.5` Hero PNG or `< 3.5 MiB` Inbox→Inline Reply GIF from `V25-W5-B`.

**2/6**
Rather than rewriting UI + backend together, we kept our strict-CSP frontend (renderer/) and locked the exact bridge:
• 283 generic invokes
• 27 push events
• 15/15/4 dedicated methods

Every Rust crate root enforces #![forbid(unsafe_code)] (except 2 audited OS FFI files).

**3/6**
Before flipping the default, we ran 12 kernel workloads (MBOX, EML, MIME, ZIP CRC-32, SQLite FTS5, MORROWJ1 replay, timeline, IPC) at 10k & 100k scale on macOS ARM64 and Windows x64.

Result: 12/12 identical SHA-256 digests across Node vs. Rust and macOS vs. Windows.

**4/6**
Windows x64 at 100k messages:
• Main Rust WS: 31.12 MiB (vs. 128.76 MiB Electron)
• Peak Job commit: 232.71 MiB (vs. 423.22 MiB Electron tree)

RAM stays flat from 10k (108.94 MiB on macOS) to 100k (108.48 MiB): SQLite pages headers instead of filling a JS heap.

> Media: Attach 100k FTS5 Search GIF from `V25-W5-B`.

**5/6**
For local AI, Morrow bundles a zero-Node Rust MCP binary (morrow-mcp-native):
• Off by default; 127.0.0.1:47831 only
• 0600 no-follow token files (nlink == 1)
• Per-mailbox scopes + untrusted_mail_data labels
• Inert drafts; default-off writes with UUID receipts

> Media: Attach MCP + Calendar Week GIF from `V25-W5-B`.

**6/6**
Write-ups & receipts:
1. Rust + OS WebViews: <BLOG_01_URL>
2. Zero-Node MCP & FTS5: <BLOG_02_URL>

Free & source-available (Apache 2.0-NC, commercial use OK). macOS is ad-hoc signed; Windows unsigned (CODE_SIGNING_POLICY.md).

---

## 6. Awesome-Lists Submission Checklist (Draft Entries — Manual Review Required)

> **Critical Pre-Submission Gate:** Several Awesome lists strictly require an **OSI-approved open-source license**. Because Morrow Mail is **source-available under `Apache 2.0-NC` (`LicenseRef-Apache-2.0-NC`)**, check each repository's current `CONTRIBUTING.md` before opening any PR. **Never** mislabel Morrow Mail as OSI open source to pass a linter or reviewer.

| Target List | Suggested Category | Draft One-Line Entry | Pre-PR Eligibility Checks |
| --- | --- | --- | --- |
| **`rust-unofficial/awesome-rust`** | Applications → Email / Desktop | `- [Morrow Mail](https://github.com/Coke1120/Morrow-Mail) - Local-first native Rust desktop email and calendar client (AppKit/WKWebView & Edge WebView2, SQLite FTS5, zero-Node MCP; source-available Apache 2.0-NC).` | Check `awesome-rust` license policy (historically prefers OSI open source — skip PR if OSI-only is strictly enforced). Confirm binary release tag & README quality. |
| **`punkpeye/awesome-mcp-servers`** (or `modelcontextprotocol/servers` community list) | Communication / Email | `- [Morrow Mail (`morrow-mcp-native`)](https://github.com/Coke1120/Morrow-Mail) 🦀 🍎 🪟 🏠 - Zero-Node local Rust MCP stdio server for desktop email via scoped loopback capability grants, cached SQLite FTS5 search, inert draft proposals, and durable write receipts (source-available Apache 2.0-NC).` | Verify exact emoji legend (`🦀` Rust, `🏠` Local, OS tags) and alphabetical ordering in target `README.md`; verify source-available eligibility. |
| **`jaywcjlove/awesome-mac`** | Mail / Email Clients | `- [Morrow Mail](https://github.com/Coke1120/Morrow-Mail) - Lightweight (<V25_MAC_SIZE>) native Rust macOS ARM64 email and calendar client with local SQLite FTS5 search and optional local MCP. [Free / Source-Available Apache 2.0-NC]` | Check `awesome-mac` badge/tag format (`Free` vs `Open Source` — **do NOT use the Open Source badge**); confirm `v2.5` release link, `<V25_MAC_SIZE>` asset measurement, and macOS ARM64 notes. |
