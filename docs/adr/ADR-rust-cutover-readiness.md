# Rust migration default-cutover readiness gate and coverage ledger

Status: Proposed cutover readiness gate under [#874](https://github.com/Coke1120/Morrow-Mail/issues/874), anchored at `rust` commit `788ebbd15c346717ae126a75f2f7e3cb97ad51fc` (including merged `#1047`, `#1048`, `#1049`, and `#1050`). Electron (`host/main.js`) remains the default production desktop launcher until every cutover gate below is cleared and explicitly approved.

Run `node scripts/check-rust-cutover-readiness.cjs` to verify the Cargo manifest inventory, paired check script existence, bundled frontend asset and `THIRD_PARTY_NOTICES.md` coverage, and the absence of undeclared Node.js/Electron runtime dependencies in the non-official native development launchers.

Related references:

- [Rust migration and packaging matrix](ADR-rust-migration-matrix.md) (baseline crate inventory; preserved unmodified here)
- [Same-machine baseline and parity](ADR-rust-baseline-parity.md)
- [Desktop bridge ABI and census](2026-12-04-rust-desktop-bridge.md)
- [Packaging and updater](../PACKAGING.md) · [Signed updates](../SIGNED_UPDATES.md) · [Code signing policy](../../CODE_SIGNING_POLICY.md) · [Third-party notices](../../THIRD_PARTY_NOTICES.md)

## Synthetic vs real-host coverage by crate

At `788ebbd15c346717ae126a75f2f7e3cb97ad51fc`, `rust/` contains **44** Cargo manifests (43 crates at `rust/*/Cargo.toml` plus `rust/mcp-initialize/stdio/Cargo.toml`), each pinned with a committed `Cargo.lock`. Most crates provide synthetic policy/protocol parity or opt-in Electron helpers; only a subset executes inside the native WKWebView/WebView2 development launchers, and none replaces live production credential, OAuth, provider-write, or signed auto-update ownership yet.

| Crate path | Coverage tier | Paired verification script(s) | Synthetic vs real-host status and remaining gap |
| --- | --- | --- | --- |
| `rust/agent-policy` | Synthetic policy parity | `check-rust-agent-policy.cjs` | Offline contract/parity only; live AI settings, grants, scheduling, and provider calls stay in JS. |
| `rust/ai-assistant` | Synthetic policy parity | `check-rust-ai-assistant.cjs` | Offline contract/parity only; real opt-in target binding and background cadence stay in JS. |
| `rust/attached-message-date` | Bundled Electron helper | `check-attached-message-preview-electron.cjs` | Exercised via Electron EML preview with JS fallback; not wired as a live native desktop owner. |
| `rust/attachment-store` | Synthetic policy parity | `check-rust-attachment-store.cjs` | Offline policy only; live attachment cache, downloads, OS file picker, and disk writes stay in JS. |
| `rust/bot-call` | Synthetic / loopback CLI parity | `check-bot-call-rust.cjs` | Parity tested against loopback fixture; JS `morrow-bot-call.js` remains default and owns production grant checks. |
| `rust/bot-mcp-parity` | Synthetic MCP parity | `check-rust-bot-mcp.cjs` | Offline schema/wire mapping parity only; live stdio transport and grant enforcement stay in `morrow-mcp.js` / `morrow-mcp.cjs`. |
| `rust/bot-server` | Synthetic loopback HTTP parity | `check-rust-bot-server.cjs` | Loopback transport/confirmation contract only; live `host/bot/server.js` grants and provider actions stay in JS. |
| `rust/cached-mail-page` | Opt-in Electron helper + native dev fixture | `check-native-cached-mail.py`, `check-native-cached-mail-renderer.js` | Synthetic SQLite snapshot reads in native dev host and opt-in Electron path; live paging and concurrent sync writes stay in JS. |
| `rust/calendar-dates` | Opt-in Electron helper + Windows Electron bundle | `check-calendar-dates-rust.js` | Staged for Windows Electron (`stage-rust-helpers-windows.js`) and opt-in macOS; Outlook/Google network calls and calendar consent stay in JS. |
| `rust/compose-assist` | Synthetic policy parity | `check-rust-compose-assist.cjs` | Offline suggestion/quote policy only; live recipient lookups, translation, and draft persistence stay in JS. |
| `rust/compose-reply` | Synthetic policy parity | `check-rust-compose-reply.cjs` | Offline reply/sender-identity contract only; live compose drafts, lineage, and provider sends stay in JS. |
| `rust/desktop-macos` | Native dev launcher (macOS ARM64) | `check-rust-desktop-macos.cjs`, `check-rust-desktop-macos-live.cjs`, `check-startup-upgrade-rust.js` | Real AppKit/WKWebView smoke + live non-credential IPC handlers (`#1050`) on macOS ARM64 with synthetic/disposable profiles; ad-hoc signed, lacks credentialed/OAuth IPC, full bridge parity, and notarization. |
| `rust/desktop-runtime` | Synthetic policy parity | `check-rust-desktop-runtime.cjs` | Offline window/session/quit policy only; live OS window management, quit confirmation, and update lifecycle stay in Electron. |
| `rust/desktop-windows` | Native dev launcher (Windows x64) | `check-rust-desktop-windows.cjs`, `check-rust-desktop-windows-live.cjs`, `check-rust-windows-package-mcp.cjs`, `check-startup-upgrade-rust.js` | Real WebView2 smoke + live non-credential IPC handlers (`#1052`), zero-Node `morrow-mcp-native.exe`, and root/Cargo/Rust-stdlib notices in `stage-dev-package.cjs` / `native-dev.nsi`; unsigned NSIS dev installer, lacks credentialed/OAuth IPC, full bridge parity, and clean non-dev host cutover. |
| `rust/eml-header` | Opt-in Electron helper + Windows Electron bundle | `check-local-import-electron.cjs` | Staged for Windows Electron; message parsing, import UI, and archive commits remain in JS. |
| `rust/imap-smtp-presets` | Opt-in Electron helper + native dev fixture | `check-imap-smtp-presets-electron.cjs` | Compile-time preset list in native dev fixture and opt-in Electron route; live credentials, OAuth, and network probing stay in JS. |
| `rust/inbox-rule-match` | Opt-in Electron helper | `check-inbox-rules-rust.js` | Opt-in predicate matching only; rule planning, fallback, and provider moves remain in JS. |
| `rust/ipc-bridge` | Compiled preload registry | `check-rust-ipc-bridge.cjs`, `check-desktop-bridge-census.js` | Compiled into native dev launchers for allowlist/error parity; runtime authority for 283 invokes / 27 events remains Electron `host/ipc.js`. |
| `rust/ipc-dispatcher` | Opt-in / dev fixture dispatcher | `check-rust-ipc-dispatcher.cjs` | Routes the 47-channel dev fixture subset in native dev launchers; Electron host owns full admission, frame lifecycle, and events. |
| `rust/local-folder-list` | Opt-in Electron helper + native dev child | `check-local-folder-list-rust.cjs`, `check-native-local-folders.py` | Disposable `--dev-profile` SQLite read in native dev host and opt-in Electron check; live folder mutations and recovery stay in JS. |
| `rust/mail-client` | Synthetic policy parity | `check-rust-mail-client.cjs` | Offline IMAP/pacing/cancellation policy only; live `remote.js`, Gmail API, SMTP, IDLE, and OAuth I/O stay in JS. |
| `rust/mail-engine` | Synthetic policy parity | `check-rust-mail-engine.cjs` | Offline retrieval/engine policy only; live `engine.js`, background/overnight jobs, and provider sessions stay in JS. |
| `rust/mail-protocol-parse` | Synthetic parsing parity | `check-rust-mail-protocol-parse.cjs` | Offline recipient/SMTP/DSN parsing only; live transport and delivery receipts stay in JS. |
| `rust/mail-rules` | Synthetic policy parity | `check-rust-mail-rules.cjs` | Offline rules/vacation/pending-send policy only; live outbox, ManageSieve, OOO, and provider writes stay in JS. |
| `rust/mail-storage` | Synthetic journal parity | `check-rust-mail-storage.cjs` | Offline transactional journal/replay parity only; live SQLite and `MORROWJ1` single-writer ownership stay in JS. |
| `rust/mailbox-state` | Synthetic policy parity | `check-rust-mailbox-state.cjs` | Offline folder/filter/identity policy only; live SQLite mutations and UI broadcasts stay in JS. |
| `rust/mailbox-transfer` | Synthetic policy parity | `check-rust-mailbox-transfer.cjs` | Offline copy/move/recovery policy only; live cross-mailbox provider execution stays in JS. |
| `rust/mbox-archive` | Synthetic archive parity | `check-rust-mbox-archive.cjs` | Offline MBOX framing/checkpoint parity only; live import/export jobs and file I/O stay in JS. |
| `rust/mbox-scan` | Bundled Windows Electron helper | `check-mbox-rust.js` | Staged for Windows Electron (`stage-rust-helpers-windows.js`); stream ownership and JS fallback stay in `mbox-reader.js`. |
| `rust/mboxrd-frame` | Bundled Windows Electron helper | `check-mbox-import-host.js`, `check-mbox-export-electron.cjs` | Staged for Windows Electron; export orchestration, file writes, and fallback stay in `mbox-export.js`. |
| `rust/mcp-initialize` | Native dev sidecar helper | `check-mcp-initialize-rust.js`, `check-mcp.js` | Handles `initialize`/`ping` beside dev launchers; full MCP stdio adapter (`morrow-mcp.cjs`) still requires Node.js 20+. |
| `rust/mcp-initialize/stdio` | Synthetic MCP stdio fixture | `check-mcp-rust.js` | Serves static `tools.json`/`fixtures.json` only; no live HTTP bridge connection or real mailbox grants. |
| `rust/mime-decode` | Bundled Electron helper (macOS + Windows) | `check-mime-decode-rust.js` | Packaged in both macOS (`after-pack.js`) and Windows (`stage-rust-helpers-windows.js`) Electron builds; MIME orchestration stays in JS. |
| `rust/morrow-mcp-native` | Zero-Node native MCP stdio adapter | `check-rust-morrow-mcp-native.cjs`, `check-rust-macos-package-mcp.cjs`, `check-rust-windows-package-mcp.cjs` | Merged (`#1048`) zero-Node Rust stdio binary forwarding `tools/list` and `tools/call` to `127.0.0.1:47831`; wired into both macOS (`package-dev.js`, `#1053`) and Windows (`stage-dev-package.cjs` + `native-dev.nsi`) dev packages with Cargo crate notices and verified without Node.js (`PATH=""`). |
| `rust/receipt-pdf` | Synthetic contract parity | `check-rust-receipt-pdf.cjs` | Offline document/admission/local-link contracts only; Chromium PDF rendering, AEAD keys, and file saves stay in Electron. |
| `rust/secrets-store` | Synthetic credential parity | `check-rust-secrets-store.cjs` | Offline key/vault/binding contracts only; macOS Keychain, Windows protected storage, and OAuth renewals stay in `secrets.js`. |
| `rust/sqlite-fts` | Synthetic search/FTS parity | `check-rust-sqlite-fts.cjs` | Offline search normalization, FTS, and journal parity only; live DB admission, repair, and ranking stay in JS. |
| `rust/startup-upgrade-fixture` | Synthetic startup/recovery writer | `check-startup-upgrade-rust.js`, `check-rust-upgrade-rollback.cjs` | Tested on sealed 300-message synthetic copies (including Windows CI shard); real production profile migration needs separate approval. |
| `rust/template-list` | Opt-in Electron helper + native dev child | `check-template-list-rust.cjs`, `check-native-template-snapshot.py` | Read-only snapshot/fixture child process in native dev hosts and opt-in Electron; live CRUD and Compose picker stay in JS. |
| `rust/timeline-ai-core` | Synthetic policy parity | `check-rust-timeline-ai.cjs` | Offline Timeline/AI filtering and budget parity only; live model dispatch, consent, and persistence stay in JS. |
| `rust/updater-policy` | Synthetic policy parity | `check-rust-updater-policy.cjs`, `check-signed-update-manifest.js` | Offline update policy parity only; real download, signature trust, installation, and rollback stay in `updater.js`. |
| `rust/zip-archive` | Opt-in Electron helper | `check-rust-zip-archive.cjs` | Opt-in ZIP attachment archive helper; orchestration, cancellation, and fallback stay in `zip-worker.js`. |
| `rust/zip-crc32` | Opt-in Electron helper | `check-zip-rust.js` | Opt-in CRC-32 checksum helper only; archive assembly and fallback stay in JS. |
| `rust/zip-directory` | Native dev fixture + Electron helper | `check-native-zip-reader.py`, `check-native-zip-reader.js` | Bounded ZIP directory preview in native dev Reader and packaged Electron route; attachment lookup and save stay in JS. |

## Desktop launchers and MCP adapter coverage

| Surface | Real-host coverage today | Synthetic / dev-only coverage | Cutover status |
| --- | --- | --- | --- |
| Electron production shell (`host/main.js`) | Full 283 generic invokes, 27 events, 15/15/4 dedicated methods; macOS ARM64 (`dir`/`zip`) and Windows x64 (`nsis`/`portable`) release pipelines. | `check-boot-path.js` shards (`mailbox`, `startup`, `integration`, `boot`) on Ubuntu and Windows CI runners. | **Active default launcher** until native Rust gates below are closed. |
| macOS Rust dev launcher (`rust/desktop-macos`) | Real AppKit/WKWebView process launch without Node/Electron (`package-dev.js` ZIP verified with `codesign --verify --deep --strict` and `otool -L`); live non-credential Rust IPC handlers merged in `#1050` (`check-rust-desktop-macos-live.cjs`). | Exercises 47-channel fixture subset + non-credential live IPC smoke, synthetic `--dev-profile` / `--isolated-mail-profile`, and 300-row `--startup-upgrade-fixture`. | **Dev-only**: ad-hoc signed, not notarized, missing credentialed/OAuth IPC, full 283-invoke/27-event parity, AI Setup, Receipt PDF bytes/save, and live mail/OAuth. |
| Windows Rust dev launcher (`rust/desktop-windows`) | Real WebView2 smoke (`check-rust-desktop-windows.cjs --windows` + `check-rust-desktop-windows-live.cjs` in Windows CI `boot` shard) and HKCU NSIS install/uninstall script (`native-dev.nsi`); staged dev package bundles zero-Node `morrow-mcp-native.exe` and notices (`check-rust-windows-package-mcp.cjs`). | Same synthetic fixture subset, non-credential live IPC smoke (`#1052`), and 300-row `--startup-upgrade-fixture`. | **Dev-only**: unsigned, untested on clean non-dev Windows host for production cutover, portable decision open, and production release NSIS packaging remains Electron. |
| MCP stdio adapter (`morrow-mcp.cjs` + `morrow-mcp-native`) | Live loopback HTTP (`127.0.0.1:47831`) tool forwarding tested against disposable profile via `scripts/check-mcp.js`; standalone zero-Node `morrow-mcp-native` (`#1048`) bundled and verified without Node.js in macOS (`package-dev.js`, `#1053`) and Windows (`stage-dev-package.cjs` + `native-dev.nsi`) dev packages. | `morrow-mcp-initialize` handles `initialize`/`ping` only (retired from macOS/Windows dev packaging); `rust/mcp-initialize/stdio` (`morrow-mcp-synthetic`) is static fixture JSON only. | **Dev packaging closed**: both macOS ARM64 (`check-rust-macos-package-mcp.cjs`) and Windows x64 (`check-rust-windows-package-mcp.cjs`) dev packages bundle `morrow-mcp-native` without `morrow-mcp.cjs` or `morrow-mcp-initialize`; release packager cutover and clean-host live grant checks remain open. |

## Bundled frontend assets and third-party notices

Both the Electron renderer and the native WKWebView/WebView2 launchers serve the same `renderer/` frontend assets:

1. **Motion (`renderer/motion.bundle.js`)**: Built from `renderer/motion-ui.js` by `scripts/bundle-motion.js`, bundling `motion` (`14.3.0`, MIT) along with locked `framer-motion`, `motion-dom`, and `motion-utils` (`MIT`). `package.json` excludes `node_modules/motion*` and `framer-motion` from ASAR because full MIT license texts are embedded in `THIRD_PARTY_NOTICES.md` by `scripts/bundle-notices.js`.
2. **PDF.js (`renderer/pdf-preview.bundle.js` + `renderer/vendor/pdfjs/`)**: Built from `renderer/pdf-preview.js` by `scripts/bundle-pdf.js`, bundling `pdfjs-dist` (`4.10.38`, Apache-2.0, Copyright 2024 Mozilla Foundation) and copying `cmaps/` (`renderer/vendor/pdfjs/cmaps/LICENSE`, Adobe BSD) and `standard_fonts/` (`LICENSE_FOXIT`, BSD; `LICENSE_LIBERATION`, SIL Open Font License 1.1). All are documented in `THIRD_PARTY_NOTICES.md`.
3. **Standalone dev MCP bundle (`morrow-mcp.cjs`)**: When `scripts/bundle-mcp.js` builds with `nativeDevelopment: true` for native dev launchers, it embeds license texts for `ajv`, `fast-deep-equal`, and `fast-uri`.
4. **Native desktop runtime notices**: Both `rust/desktop-macos/package-dev.js` and `rust/desktop-windows/stage-dev-package.cjs` (along with `rust/desktop-windows/installer/native-dev.nsi`) copy `LICENSE`, `LICENSE-MIT`, `NOTICE`, `THIRD_PARTY_NOTICES.md`, Cargo crate licenses (`scripts/rust-crate-licenses.js`), and Rust standard library notices (`COPYRIGHT-library.html` + `licenses/`) into `licenses/`. Production Electron/NSIS release packaging remains gated by `package.json` / `scripts/after-pack.js` / `scripts/stage-rust-helpers-windows.js` until cutover.

## Remaining default-cutover gates

Switching the default desktop launcher away from Electron requires closing all five gates below and recording verified evidence:

1. **Windows clean-host NSIS and WebView2 acceptance**:
   - Execute full install, launch, profile upgrade, uninstall, and rollback checks of the production-candidate Windows x64 NSIS installer on a clean Windows host without Node.js, Electron, or build tools installed.
   - Verify Microsoft Edge WebView2 Evergreen Runtime detection, missing-runtime guidance, and single-instance / deep-link (`morrow-message:`) registration.
   - Finalize the Windows portable `.exe` decision (native replacement or explicit retirement) and integrate SignPath.io / Authenticode signing per [Code signing policy](../../CODE_SIGNING_POLICY.md) (`stage-dev-package.cjs` and `native-dev.nsi` already bundle `THIRD_PARTY_NOTICES.md` + Cargo crate + Rust stdlib notices).
2. **macOS Developer ID signing, notarization, and Gatekeeper approval**:
   - Replace ad-hoc signing (`identity: "-"` in `scripts/sign-macos.js` and `rust/desktop-macos/package-dev.js`, with `notarize: false`, `hardenedRuntime: false`, and `gatekeeperAssess: false` in `package.json`) with Developer ID Application signing, Hardened Runtime entitlements compatible with WKWebView and child Rust helpers, Apple notarization, and stapling.
   - Verify `codesign --verify --deep --strict` and `spctl --assess --type execute` pass without manual quarantine bypass (`UPDATE_MANUAL_TRUST`) on a clean macOS ARM64 host lacking Node/Electron.
3. **100k+ performance and memory parity baseline**:
   - `#1049` (`6aaaa42`) extended [ADR-rust-baseline-parity](ADR-rust-baseline-parity.md) to **100k+ synthetic heavy-mail** parity on macOS ARM64 (`12/12` SHA-256 parity).
   - Remaining gap: extend 100k+ parity to Windows x64, and measure matched user actions, total process-tree RSS (launcher + WebView + helpers), cold/warm startup, FTS5 rebuild/search, MBOX ingest/export, and cancellation/restart recovery under real desktop profiles.
4. **Zero-Node MCP packaging and full desktop bridge parity**:
   - `#1048` (`b159b0f`) merged `rust/morrow-mcp-native`, and macOS (`#1053`) + Windows (`stage-dev-package.cjs` + `native-dev.nsi`) dev packages now bundle `morrow-mcp-native` without `morrow-mcp.cjs` or `morrow-mcp-initialize`; remaining MCP gate is release packager cutover and verifying end-to-end loopback grants and write receipts on a Node-free host.
   - `#1050` (`788ebbd`, macOS) and `#1052` (`40e770f`, Windows) wired non-credential live Rust IPC handlers; remaining bridge parity gates cover credentialed/OAuth IPC, AI Setup, Receipt PDF rendering/save, and remaining Electron-only channels/events.
5. **Security review and credential / provider-write authorization**:
   - Run a formal security review (`.cursor/skills/security-audit/SKILL.md`) covering process/frame admission, local-link / attachment confinement, Keychain (`mac-secrets.js`) and Windows DPAPI (`win-secrets.js`) migration, OAuth callback/token refresh (`docs/OAUTH.md`), live Gmail/Graph/IMAP/SMTP/ManageSieve writes, and signed update trust roots (`docs/SIGNED_UPDATES.md`).
   - Obtain explicit maintainer approval from Leo Ho before migrating credentials, changing `.github/workflows/release.yml`, or flipping the default launcher.
