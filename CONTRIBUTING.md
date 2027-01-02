# Contributing to Morrow Mail

Thank you for considering a contribution to **Morrow Mail**. Morrow Mail is a lightweight, local-first, **source-available (`Apache 2.0-NC`)** native Rust desktop email and calendar client for macOS and Windows.

This guide covers how branches, local builds, tests, feature manifests, and license terms work in this repository. For deeper subsystem rules and architectural history, see [AGENTS.md](AGENTS.md) and [docs/adr/](docs/adr/).

---

## 1. Branch & Pull Request Workflow

- **Target branch (`base=dev`):** Open all feature, fix, and documentation pull requests against **`dev`**. Never open PRs directly against `main` or push to `main` unless explicitly coordinated with the maintainer for a release.
- **No force-push to shared branches:** Never force-push `dev` or `main`.
- **Keep PRs focused:** Combine closely related fixes into a single cohesive PR, and avoid unrelated formatting churn.
- **Record durable decisions in ADRs:** Structural architecture, security, storage, or process decisions belong in [`docs/adr/`](docs/adr/). Keep lightweight UX backlog items in GitHub Issues.
- **Run affected checks locally first:** Include the exact verification commands you ran and their pass summary in your PR description.

---

## 2. Product Principles & Scope

Pull requests and Issues are reviewed against five core principles (see also [ROADMAP.md](ROADMAP.md)):

1. **Everyday value:** Prioritize routine reading, searching, composing, triage, and sending workflows over niche one-offs.
2. **Safety first:** Prefer changes that make phishing, misdirected mail, partial writes, or lost work visible before the user acts.
3. **Lightweight & zero bundled LLMs:** Do **not** bundle or auto-download OCR engines, local LLM weights, Electron/Chromium runtimes, or resident background daemons. Changes that expand persistent SQLite schemas, slow down the mail list / search / message-open critical paths, or materially grow `renderer/app.js` require before/after measurements.
4. **Reuse before adding subsystems:** Extend existing native crates, MIME/PDF/ZIP pipelines, and Preview Send checks before introducing new dependencies or subsystems.
5. **No duplication:** Avoid duplicating OS-native utilities or adding unrequested developer-only inspection panels to end-user surfaces.

---

## 3. Local Development Environment

### Prerequisites

- **Rust & Cargo toolchain:**
  - **macOS (ARM64):** `aarch64-apple-darwin` target + Xcode Command Line Tools.
  - **Windows (x64):** `x86_64-pc-windows-msvc` target + Visual Studio / MSVC Build Tools (plus NSIS for `npm run dist:win`).
- **Node.js 20+ and `npm`:** Used for bundling first-party renderer assets (`motion`, `pdfjs-dist`, notices), running verification scripts, and invoking packaging helpers. End-user release builds ship zero Node.js runtime.

### Crate Layout & `CARGO_INCREMENTAL=0`

Morrow Mail intentionally keeps independent Rust crates under `rust/` — each with its own `Cargo.toml` and pinned `Cargo.lock`, with **no root Cargo workspace** (see [`docs/adr/2026-12-09-cargo-target-dir-sharing.md`](docs/adr/2026-12-09-cargo-target-dir-sharing.md)).

- Always pass `--manifest-path rust/<crate>/Cargo.toml` when invoking `cargo` directly.
- Set `CARGO_INCREMENTAL=0` during local builds and test runs to keep target disk usage predictable and avoid incremental-cache bloat across multiple crates.
- Optionally set a dedicated `CARGO_TARGET_DIR` per checkout/worktree so scripts resolved through `scripts/lib/cargo-target-dir.js` do not leave large `target/` trees inside individual `rust/<crate>/` directories. Do not share one `CARGO_TARGET_DIR` concurrently across parallel processes (several crates build identically named binaries such as `morrow-template-list` or `examples/parity`).

### Install, Launch & Verify

```bash
# 1. Install JS build/test dependencies and generate bundled frontend assets
npm install

# 2. Build and launch the native Rust desktop shell (AppKit/WKWebView or Edge WebView2)
CARGO_INCREMENTAL=0 npm start

# 3. Run the full verification suite
CARGO_INCREMENTAL=0 npm run check
```

To iterate faster on a specific area, run an individual shard or targeted check script:

```bash
# Sharded boot-path suites
CARGO_INCREMENTAL=0 node scripts/check-boot-path.js --shard mailbox
CARGO_INCREMENTAL=0 node scripts/check-boot-path.js --shard startup
CARGO_INCREMENTAL=0 node scripts/check-boot-path.js --shard integration
CARGO_INCREMENTAL=0 node scripts/check-boot-path.js --shard boot

# Standalone repository & security gates
CARGO_INCREMENTAL=0 node scripts/check-rust-cutover-readiness.cjs
CARGO_INCREMENTAL=0 node scripts/check-rust-security-invariants.cjs
node scripts/check-project-license.js
node scripts/check-local-paths.js
```

> **Testing rule:** All tests and fixtures must use synthetic, disposable profiles and mocked transports. Never access real mailboxes, real OS Keychain/DPAPI entries, live OAuth accounts, or live AI providers in automated checks.

---

## 4. Features Manifest ADR Rules

Every user-facing capability or behavior change must update the in-app **Features** catalog in the same PR, following [`docs/adr/2026-11-25-feature-manifests.md`](docs/adr/2026-11-25-feature-manifests.md):

1. Add or update the feature's JSON manifest in `renderer/features/` (`id`, `title`, `category`, `blurb`). For new routine entries, use `900-<id>.json` with a unique lower-case `kebab-case` ID matching the filename. Keep the existing filename when editing an existing entry.
2. Add or update the paired independent expectation tuple `[id, title, category, blurb]` under the exact same filename in `scripts/check-boot-path/features/`.
3. Describe **shipped behavior only** — include real permission, scope, and cancellation limits, and keep the **CLI** tab aligned when changing bot/MCP operations.
4. **Do not commit `renderer/features-catalog.js`.** It is generated automatically from `renderer/features/*.json` (via `node scripts/check-boot-path/feature-catalog.js`, `npm install`, `npm start`, and `npm run check`) and is git-ignored.

Verify manifest parity with:

```bash
node scripts/check-boot-path/feature-catalog.js
node --test scripts/check-boot-path/feature-catalog.test.js
```

---

## 5. Engineering & Security Guardrails

- **CSP & DOM safety:** First-party renderer code runs under a strict `Content-Security-Policy` (`default-src 'none'; style-src 'self'; script-src 'self'`). Do not introduce `innerHTML`, `outerHTML`, `insertAdjacentHTML`, `eval`, or inline HTML `style="..."` attributes — construct DOM nodes with `createElement` / `createElementNS`.
- **Rust memory safety:** Every Rust crate root under `rust/` enforces `#![forbid(unsafe_code)]`, except the two audited single-file OS FFI boundaries (`rust/secrets-store/src/os_ffi.rs` for Keychain/DPAPI and `rust/desktop-windows/src/os_dialogs_ffi.rs` for Win32 STA dialogs). Run `node scripts/check-rust-security-invariants.cjs` after Rust changes.
- **Credentials & OAuth separation:** Follow [`docs/OAUTH.md`](docs/OAUTH.md) and [`docs/adr/2026-10-27-keychain-read-deadlines.md`](docs/adr/2026-10-27-keychain-read-deadlines.md). Keep Google Calendar consent separate from mail, keep Microsoft IMAP/SMTP separate from the Graph feature bundle, and never pass secrets in process `argv` or logs.
- **No hardcoded local paths:** Keep scripts, tests, and docs free of machine-specific home or volume paths (`node scripts/check-local-paths.js`).
- **Accessibility & motion:** Preserve semantic labels, keyboard navigation, decorative-icon attributes, and `prefers-reduced-motion` behavior.

---

## 6. Licensing & Contribution Terms (`Apache 2.0-NC`)

Morrow Mail is **source-available** under the **[Apache 2.0-NC License](LICENSE)** (`SPDX-License-Identifier: LicenseRef-Apache-2.0-NC`), Copyright (c) 2026 Leo Ho / HWL-HK.

- **Contribution terms (Section 5 of `LICENSE`):** Unless you explicitly state otherwise, any Contribution you intentionally submit for inclusion in Morrow Mail is licensed under the terms and conditions of the [Apache 2.0-NC License](LICENSE), without additional terms or conditions.
- **Accurate project terminology:** Because `Apache 2.0-NC` withholds license rights from Excluded Parties defined in Section 10, it is a **source-available** license rather than an OSI-approved open-source license. Describe Morrow Mail as **source-available (`Apache 2.0-NC`)** in documentation, UI copy, and metadata — do not describe the product as `"open-source"` (enforced by `node scripts/check-project-license.js`).
- **Historical & third-party licenses:** Earlier releases and previously MIT- or Apache-2.0-licensed portions retain their original terms in [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE-2.0](LICENSE-APACHE-2.0) (see [NOTICE](NOTICE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)). Do not add external tracking pixels to documentation or UI.
- **Commercial use:** Commercial use is welcome. For tailor-made services or licensing questions, contact [leo@hwl-hk.com](mailto:leo@hwl-hk.com).

All contributors are expected to follow our [Code of Conduct](CODE_OF_CONDUCT.md).
