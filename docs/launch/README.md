# Morrow Mail `v2.5` Launch Content Kit (Local Drafts Only)

> **Status: Local Drafts — Zero External Publishing**
> Every file in `docs/launch/` is an in-repo editorial draft for maintainer review. Do **not** publish, cross-post, or submit any draft or Awesome-list PR automatically.

## Contents

| File | Purpose | Primary Technical Sources |
| --- | --- | --- |
| [`blog-01-cutting-electron-rust-100k-mail.md`](blog-01-cutting-electron-rust-100k-mail.md) | Deep Engineering Essay #1: Replacing Electron with modular Rust crates + native OS WebViews (`15.64 MiB` Gate A / `15.83 MiB` `v2.0.0` Release cutover installers, `108.48 MiB` warm RAM at 100k messages on macOS ARM64, `31.12 MiB` main WS / `232.71 MiB` peak Job commit on Windows x64). | [`docs/performance/rust-874-baseline.md`](../performance/rust-874-baseline.md), [`docs/adr/ADR-rust-cutover-readiness.md`](../adr/ADR-rust-cutover-readiness.md), [`docs/adr/ADR-rust-baseline-parity.md`](../adr/ADR-rust-baseline-parity.md) |
| [`blog-02-zero-node-local-mcp-fts5-safety.md`](blog-02-zero-node-local-mcp-fts5-safety.md) | Deep Engineering Essay #2: Zero-Node local email MCP (`morrow-mcp-native`), `127.0.0.1:47831` loopback capability grants, durable write idempotency, and cooperative SQLite FTS5 + `MailDbEngine` safety boundaries. | [`docs/MCP.md`](../MCP.md), [`docs/BOT_BRIDGE.md`](../BOT_BRIDGE.md), [`docs/adr/2026-10-27-cooperative-search-index.md`](../adr/2026-10-27-cooperative-search-index.md), [`docs/adr/2026-12-24-phase1-storage-wal-and-runtime.md`](../adr/2026-12-24-phase1-storage-wal-and-runtime.md), [`docs/adr/ADR-rust-security-review.md`](../adr/ADR-rust-security-review.md) |
| [`social-launch-kit.md`](social-launch-kit.md) | Non-hype engineer-to-engineer community launch drafts for Show HN, `r/rust`, `r/macapps`, `r/LocalLLaMA`, an X/Twitter thread, and an Awesome-lists submission checklist. | [`README.md`](../../README.md), [`LICENSE`](../../LICENSE), [`CODE_SIGNING_POLICY.md`](../../CODE_SIGNING_POLICY.md) |

---

## Pre-Publish Checklist (Human Maintainer Sign-Off)

Complete every item before publishing any article or community post:

1. **Benchmark & Metric Fidelity**
   - [ ] Re-verify all memory, latency, installer-size, and SHA-256 parity numbers against [`docs/performance/rust-874-baseline.md`](../performance/rust-874-baseline.md) and [`docs/adr/ADR-rust-cutover-readiness.md`](../adr/ADR-rust-cutover-readiness.md).
   - [ ] Confirm crate counts match the release tag being announced (44 Cargo manifests at the `v2.0.0` cutover baseline; 46 on `dev` after Phase 1 `rust/fs-guard` and `rust/storage-core`).
   - [ ] Keep known limitations explicit (ad-hoc macOS signing / unsigned Windows installer pending Developer ID notarization & SignPath; live real-provider human OAuth consent outside automated CI).
2. **License & Terminology Compliance**
   - [ ] Run `node scripts/check-project-license.js` and `node scripts/check-local-paths.js` and verify both exit `0`.
   - [ ] Verify every draft describes Morrow Mail as **source-available (`Apache 2.0-NC`)** — never as an OSI `"open-source"` product.
   - [ ] Before submitting any Awesome-list PR (`awesome-rust`, `awesome-mcp-servers`, `awesome-mac`), verify that list's current license eligibility rules for source-available software.
3. **Release & Storefront Assets Ready**
   - [ ] Confirm the `v2.5` release tag is live on GitHub Releases (`Morrow-Mail-arm64-mac.zip`, `Morrow-Mail-Setup.exe`, `Morrow-Mail.exe`) and replace any `<RELEASE_URL>` / `<BLOG_01_URL>` / `<BLOG_02_URL>` placeholders.
   - [ ] Measure the published `v2.5` Release assets and replace every `<V25_MAC_SIZE>` and `<V25_WIN_SIZE>` placeholder in [`social-launch-kit.md`](social-launch-kit.md) before publishing (do not present `v2.0.0` cutover sizes as `v2.5` download sizes).
   - [ ] Confirm `README.md` Light/Dark Hero screenshots (`docs/images/v25-hero-{light,dark}.png`) and `< 3.5 MiB` motion GIFs are merged and rendering cleanly on GitHub.
   - [ ] Confirm Homebrew tap (`Coke1120/tap/morrow-mail`) and Winget (`Coke1120.MorrowMail`) install commands work if included in the final posts.
4. **Clean-Copy Hygiene**
   - [ ] Confirm zero personal emails, real OAuth tokens, machine-local paths, or internal workflow jargon appear in any post, screenshot, or GIF.
