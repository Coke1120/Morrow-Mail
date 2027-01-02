# Cutting Electron from a 100k-Message Desktop Mail Client: 44 Rust Crates, Native OS WebViews, ~15 MiB Installers, and 108 MiB RAM

> **Draft Notice:** Local technical article draft for Morrow Mail (`Coke1120/Morrow-Mail`). All benchmark figures below are taken verbatim from [`docs/performance/rust-874-baseline.md`](../performance/rust-874-baseline.md), [`docs/adr/ADR-rust-cutover-readiness.md`](../adr/ADR-rust-cutover-readiness.md), and [`docs/adr/ADR-rust-baseline-parity.md`](../adr/ADR-rust-baseline-parity.md).

---

## Outline

1. **Why we left Electron (and what we measured before writing a line of replacement shell code)**
2. **The migration constraint: keep the first-party CSP UI, replace the host piece by piece**
3. **Why 44 independent Rust crates (no root Cargo workspace) instead of one monolith**
4. **Bridging 283 invokes, 27 events, and native AppKit/WKWebView + Edge WebView2**
5. **The measured 10k and 100k dual-OS results (including the caveats)**
6. **Retiring `host/` completely — and what still stays honest on the limitation list**

---

## 1. The Starting Point: Measuring Electron Before Touching Anything

Most desktop mail clients sit open for ten hours a day. When an email app ships its own Chromium and Node.js runtime, you pay that memory and installer tax permanently — even when the inbox is idle.

Before cutting over to Rust under [#874](https://github.com/Coke1120/Morrow-Mail/issues/874), we pinned a reproducible baseline on the Electron runtime (`ef95b46f` on an Apple M4, 32 GiB RAM, macOS 27.0.1 ARM64, running Electron 33.4.11 with embedded Node 20.18.3 and Chromium 130.0.6723.191; recorded in [`docs/performance/rust-874-baseline.md`](../performance/rust-874-baseline.md)):

- **Electron main process RSS alone** sat at **`207.88–210.17 MiB`** on fresh launch (`10,867 / 1,866 / 706 ms` across three launch-to-load samples) and **`206.78–207.67 MiB`** on restart (`780 / 671 / 663 ms`).
- **Full Electron process-tree working set** (Browser + GPU + Utility + two Tab processes, measured on the same Apple M4 in the cutover parity suite) reached **`553.75 MiB`** on a fresh disposable profile (`580,648,960` bytes) and **`552.36 MiB`** on restart.
- **On Windows x64 (`windows-2022`)**, Electron's fresh disposable profile took **`128.76 MiB`** main RSS (`135,016,448` bytes) and **`423.22 MiB`** process-tree RSS (`443,777,024` bytes).
- **Standalone 10,000-message host operations** in Node (with synthetic 4 KiB ordinary bodies and 64 KiB thread bodies) sampled up to **`493.50 MiB`** RSS. Cached 200-row list reads took `6.85 ms` p50 (`7.74 ms` p95) and cached opens took `8.83 ms` p50 (`9.33 ms` p95), while a warm-cache reopen plus first cached list hit `1,818.12 ms` p50 (`6,277.92 ms` p95) and an unchanged 40-message sync hit `72.76 ms` p50 (`1,040.24 ms` p95). The 50,000-message USB fixture had to be stopped after eight minutes during repeated database copies.
- **In the hidden-window UI harness** (a two-account fixture including a 6,401-message folder), 200-row Inbox listing took `56.76 / 53.01 ms`, attachment filtering took `6.69 / 5.92 ms`, indexed local search took `4.66 / 5.51 ms`, second-page paging took `33.18 / 50.67 ms`, and revealing/focusing a row on page 33 took `402.63 / 320.32 ms`.

Those numbers gave us a concrete engineering question: **could we keep the exact same local-first HTML/CSS/JS renderer (`renderer/`) under a strict Content Security Policy, replace the entire Electron + Node host with native Rust + OS WebViews (`AppKit/WKWebView` on macOS, `Edge WebView2` on Windows), and verify byte-for-byte parity at 100,000 messages before flipping the default?**

---

## 2. Keeping the Frontend, Replacing the Engine Underneath

Rewriting both the UI and the backend at the same time is how desktop rewrites stall for two years. Instead, Morrow Mail kept `renderer/` — a first-party, framework-free UI served under `Content-Security-Policy: default-src 'none'; style-src 'self'; script-src 'self'` — and locked the exact bridge contract between frontend and host:

- **`283`** generic IPC invoke channels
- **`27`** host-to-renderer push events
- **`15 / 15 / 4`** dedicated methods across the main renderer, AI Setup window, and Receipt PDF surface

Every native shell enforces strict origin and preload confinement rather than relying on Electron defaults:

- **macOS (`rust/desktop-macos`, AppKit + `WKWebView`):** Runs Objective-C/AppKit calls in an isolated `morrow-webview` child adapter (`rust/desktop-macos/src/webview.m`), uses an ephemeral `WKWebsiteDataStore nonPersistentDataStore`, restricts `WKUserScript` injection to `forMainFrameOnly:YES` on `morrow://local/renderer/`, locks navigation strictly to the per-view entry URL, disables JavaScript entirely (`allowsContentJavaScript = NO`) on offscreen PDF print/render views, and passes IPC replies through parameterized `callAsyncJavaScript:arguments:` instead of string concatenation.
- **Windows (`rust/desktop-windows`, `Edge WebView2`):** Serves assets on `https://morrow.localhost/renderer/` (`with_https_scheme(true)`), disables DevTools and popup windows, disables JavaScript on receipt render WebView2 views, sets `X-Content-Type-Options: nosniff` and strict CSP headers, and routes all `evaluate_script` JSON payloads through `js_json_arg` (`JSON.parse(...)` with `<`, `>`, `&`, `\u{2028}`, and `\u{2029}` escaped).

Every Rust crate root under `rust/` declares `#![forbid(unsafe_code)]`, with only two audited single-file OS FFI boundaries:

1. `rust/secrets-store/src/os_ffi.rs` — native macOS Keychain (`SecItem*`) and Windows DPAPI (`CryptProtectData` / `CryptUnprotectData`), eliminating legacy Node `argv` secret exposure while staying compatible with existing DPAPI v1/v2 profiles.
2. `rust/desktop-windows/src/os_dialogs_ffi.rs` — a bounded (`<= 280` lines; currently `278` lines, enforced by `MAX_WINDOWS_DIALOGS_FFI_LINES = 280` in `scripts/check-rust-security-invariants.cjs`) FFI boundary covering STA-thread Win32 `IFileOpenDialog` / `IFileSaveDialog` / `MessageBoxW` dialogs plus Reader PDF menu subclassing, WebView2 PDF printing, and crash-handler hooks (`install_reader_pdf_menu`, `print_webview_to_pdf_bytes`, `attach_process_failed_handler`).

---

## 3. Why 44 Independent Rust Crates (and No Root Cargo Workspace)

At the `v2.0.0` cutover baseline (`8d5523c7`), `rust/` contained **44 Cargo manifests** (43 crates at `rust/*/Cargo.toml` plus `rust/mcp-initialize/stdio/Cargo.toml`), each with its own committed `Cargo.lock` and **no top-level Cargo workspace**. (Post-cutover Phase 1 work on `dev` subsequently added two more `#![forbid(unsafe_code)]` internal crates — `rust/fs-guard` and `rust/storage-core` — bringing the current repository total to **46** Cargo manifests.)

Why avoid a single root Cargo workspace? Three practical reasons documented in [`docs/adr/2026-12-09-cargo-target-dir-sharing.md`](../adr/2026-12-09-cargo-target-dir-sharing.md) and [`docs/adr/ADR-rust-cutover-readiness.md`](../adr/ADR-rust-cutover-readiness.md):

1. **Incremental migration with strict blast-radius control:** Domain crates (`mime-decode`, `mbox-scan`, `mboxrd-frame`, `zip-crc32`, `sqlite-fts`, `mail-storage`, `receipt-pdf`, `updater-policy`, `bot-server`, `morrow-mcp-native`, etc.) could each ship with their own paired Node differential test (`scripts/check-rust-*.cjs`) and prove exact SHA-256 parity against the legacy JS implementation before wiring into `desktop-runtime::live_core`.
2. **Feature isolation across binaries:** Unifying 44+ manifests into one workspace would unify crate feature sets across unrelated binaries (such as the zero-Node MCP adapter vs. desktop launchers) and collide on shared binary names like `morrow-template-list` and `examples/parity`.
3. **1:1 packaging & license auditability:** `scripts/check-rust-cutover-readiness.cjs` and `scripts/check-rust-packaging-audit.cjs` verify every Cargo manifest, paired test script, and bundled Cargo crate license notice (`459` crate notices in the macOS package; `515` in the Windows installer).

---

## 4. Proving Parity Before Flipping the Switch: 12/12 SHA-256 Digests at 100k Scale

Performance numbers mean nothing if the replacement parses MIME headers slightly differently or drops rows from an MBOX import. Before authorizing the `v2.0.0` cutover, we ran the same synthetic fixtures through both Node and Rust on both macOS ARM64 (`Apple M4`, `macOS 27.0.1`) and Windows x64 (`windows-2022`, `AMD EPYC 9V45`) and hashed the serialized outputs.

All **12 / 12 kernel comparison pairs** produced **identical SHA-256 digests** across Node vs. Rust and across macOS ARM64 vs. Windows x64 at both `10k` and `100k` scales (`docs/adr/ADR-rust-cutover-readiness.md` Gate 3, `docs/adr/ADR-rust-baseline-parity.md`).

Selected `100k`-scale kernel parity medians on Apple M4 (`rust@6aaaa42d`, 3 fresh-process runs per pair):

| 100k Kernel Workload | Node Median (`ms` / Root `MiB`) | Rust Median (`ms` / Root `MiB`) | Exact SHA-256 Parity |
| --- | ---: | ---: | --- |
| `mbox-frame` (`22,000,000` B bodies) | `170.7 ms` / `245.69 MiB` | **`28.1 ms` / `24.86 MiB`** | Identical (`da96eb14…`) |
| `mime` (`262,144` B Windows-1252) | `105.0 ms` / `56.09 MiB` | **`4.4 ms` / `2.64 MiB`** | Identical (`7b6984fb…`) |
| `mime-header` (`4,000` encoded-word pairs) | `105.0 ms` / `57.95 MiB` | **`5.1 ms` / `2.22 MiB`** | Identical (`cf91b2dd…`) |
| `zip-crc32` (`96 × 1 MiB` entries) | `289.5 ms` / `144.62 MiB` | **`208.7 ms` / `1.78 MiB`** | Identical (`19eb2eae…`) |
| `sqlite-fts` (`100,000` rows, 512 hits) | `90.0 ms` / `46.34 MiB` | **`4.1 ms` / `3.27 MiB`** | Identical (`7db16197…`) |
| `sqlite-search` (`100,000` rows, `217 MiB` DB, 9 queries) | `918.9 ms` / `147.34 MiB` | **`638.3 ms` / `21.22 MiB`** | Identical (`97711427…`) |
| `morrowj1-replay` (`200` frames / `100,000` rows) | `242.9 ms` / `72.11 MiB` | **`157.2 ms` / `16.50 MiB`** | Identical (`ce208972…`) |
| `timeline` (`128` Unicode split requests) | `303.5 ms` / `95.69 MiB` | **`95.8 ms` / `7.66 MiB`** | Identical (`47944c2c…`) |
| `ipc` (`283` invokes + `27` events census) | `91.1 ms` / `45.44 MiB` | **`3.8 ms` / `1.98 MiB`** | Identical (`a0e0e25d…`) |

*(Note: `mbox-archive`'s parity example passes `41.78 MiB` (`43,808,431` bytes) of JSON integer byte arrays over stdio, which inflated that specific harness binary to `1,092.98 MiB` RSS — not representative of streaming production MBOX import. We kept that outlier in the published receipt rather than hiding it.)*

---

## 5. Packaged Dual-OS Results: ~15 MiB Installers and 100k-Message Memory

Once `desktop-runtime::live_core` and all 10 domain Spokes were wired into `desktop-macos` and `desktop-windows`, we measured the actual installed release packages across Gates A–F on both operating systems (`mac-gates-10k.json` / `mac-gate-c-100k.json` at `@86449b6d`; GitHub Actions `windows-2022` Run `47671737251` at `@59a74a9e`):

### Installer Footprint (`v2.0.0` Cutover Baseline — Zero Bundled Chromium or Node.js)

| Release Artifact (`v2.0.0` Cutover Gate A) | Measured Size | Verification Highlights |
| --- | ---: | --- |
| **macOS ARM64 ZIP** (`Morrow-Mail-arm64-mac.zip`) | **`15.64 MiB`** (`16,397,138` bytes; `v2.0.0` Release: `15.83 MiB` / `16,602,690` bytes) | `codesign --verify --deep --strict` (ad-hoc), `otool -L` system-library-only audit, `459` Crate notices, Ed25519 manifest check |
| **Windows x64 NSIS Installer** (`Morrow-Mail-Setup.exe`) | **`14.75 MiB`** (`15,462,372` bytes) | `236` blockmap chunks, `1,342` installed entries, `515` Crate notices, `un.CheckTree` junction guard, missing-WebView2 exit code `2` |
| **Windows x64 Portable** (`Morrow-Mail.exe`) | **`14.71 MiB`** | Native single-file portable package preserving protocol/profile isolation |

*(Version progression note: The table above records the `v2.0.0` cutover baseline. As post-cutover features landed through `v2.4.6`, packaged sizes grew to `22.19 MiB` for the macOS ARM64 ZIP, `21.23 MiB` for the Windows x64 NSIS installer, and `21.19 MiB` for the Windows x64 Portable build — still with zero bundled Chromium or Node.js.)*

### Packaged Desktop Memory & Launch at 10k and 100k Messages

| Platform & Scale | Native Rust Cold Launch / Memory | Native Rust Warm Launch / Memory | Legacy Electron Baseline | Notes |
| --- | --- | --- | --- | --- |
| **macOS ARM64 (`10k`)** | `2,763.58 ms` · **`108.13 MiB`** | `2,653.95 ms` · **`108.94 MiB`** | `553.75 MiB` process-tree (`211.30 MiB` main) | `zeroOrphanProcesses: true` |
| **macOS ARM64 (`100k`)** | `2,663.26 ms` · **`108.17 MiB`** | `2,648.92 ms` · **`108.48 MiB`** | `553.75 MiB` process-tree | **`5.1×` lower memory (`-80.4%`)** |
| **Windows x64 (`10k`)** | `5,815.2 ms` · **`229.14 MiB`** Peak Job Commit / **`31.15 MiB`** Main WS (`558.4 MiB` summed WS) | `5,736.12 ms` · **`229.55 MiB`** Peak Job Commit / **`31.12 MiB`** Main WS (`555.57 MiB` summed WS) | `423.22 MiB` process-tree / `128.76 MiB` Main WS | Well under `768 MiB` guardrail |
| **Windows x64 (`100k`)** | `6,364.3 ms` · **`232.1 MiB`** Peak Job Commit / **`34.68 MiB`** Main WS (`552.92 MiB` summed WS) | `5,491.47 ms` · **`232.71 MiB`** Peak Job Commit / **`31.12 MiB`** Main WS (`553.73 MiB` summed WS) | `423.22 MiB` process-tree / `128.76 MiB` Main WS | **`4.1×` lower Main WS (`-75.8%`)**; `zeroOrphanProcesses: true` |

Two engineering details in that table deserve calling out honestly:

1. **Flat memory from `10k` to `100k` messages:** On macOS ARM64, going from 10,000 to 100,000 cached messages changed packaged warm memory from `108.94 MiB` to `108.48 MiB` — effectively flat because headers are paged out of SQLite rather than materialized into a JS heap.
2. **Windows WebView2 shared-page accounting:** On Windows, Edge WebView2 spawns a multi-process Chromium tree whose processes share mapped `msedge.dll` pages. Summing every process's working set produces `553.73 MiB` (which double-counts shared read-only pages), while the Win32 Job Object's **`PeakJobMemoryUsed` (`232.71 MiB` unique committed charge)** and the Rust host's **`31.12 MiB` main working set** reflect the actual private memory footprint.

---

## 6. Retiring `host/` Completely — and Keeping Limitations Honest

After `v2.0.0` shipped, we didn't leave a rotting Electron fallback behind. Across three cleanup slices (`RH-1` through `RH-3`), we deleted the entire legacy `host/` directory, removed 15 Electron/Node native-gyp packages (`electron`, `electron-builder`, `electron-updater`, `better-sqlite3`, `imapflow`, `nodemailer`, `mailparser`, `mailauth`, `libmime`, `@zone-eu/mailsplit`, `htmlparser2`, `jose`, `sql.js`, `@ui-sdk/*`, `ajv-formats`), and wired `scripts/check-rust-packaging-audit.cjs` to fail CI if any retired package or `host/` file sneaks back in.

We also keep our current limitations explicit:

- **Code signing:** macOS builds are currently ad-hoc signed (`codesign --verify --deep --strict`, quarantine preserved) with Ed25519 manifest authentication for updates, and Windows installers are unsigned pending SignPath Authenticode approval. See [`CODE_SIGNING_POLICY.md`](../../CODE_SIGNING_POLICY.md).
- **Automated OAuth coverage:** Automated CI verifies loopback PKCE, native Keychain/DPAPI FFI (`realWindowsDpapiVerified: true`), and synthetic provider writes, while live real-provider human OAuth consent remains a manual acceptance step.
- **License model:** Morrow Mail is **source-available under `Apache 2.0-NC`** (`LicenseRef-Apache-2.0-NC`). Full source inspection, modification, and commercial use are welcome, subject to Section 10's Excluded Party clause.

If you want to inspect the architecture, reproduce the benchmarks, or build from source on macOS ARM64 or Windows x64, start at [`README.md`](../../README.md) and [`CONTRIBUTING.md`](../../CONTRIBUTING.md).
