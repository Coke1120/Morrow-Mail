# Rust timeline and AI preprocessing

Accepted for the standalone Rust migration slice in #874.

## Decision

Use a separate Safe Rust library for deterministic processing of captured mail. Normalize cached RFC 3339 mail timestamps to UTC milliseconds, with unknown dates kept last and excluded from the period bounds. Keep dates mentioned in the body as attributed evidence. Port ordered timeline parts, stable evidence deduplication, JSON-byte splitting and Case Timeline evidence rows.

Use an explicit per-operation context value for the inherited consent stamp and background state. The existing host continues to own source selection, sender and account checks, current authorization, cancellation, persistence and provider I/O. A captured stamp is an input to the consent check. The context value has no global state and does not grant access.

Summary preprocessing takes typed, cached mail fields and a plain-text fallback produced by the existing HTML converter. It keeps the current JSON request budgets, paragraph preference, coverage warnings and response validation. After the host approves excerpt scope, the Rust request also includes the exact included and downloaded character counts when later text is omitted. Rust accepts valid Unicode strings and truncates headers at scalar boundaries. The date contract covers RFC 3339 cache timestamps with explicit offsets. Legacy JavaScript date parsing and malformed UTF-16 input stay at the host boundary.

## Verification

From the repository root, with the Node and Cargo dependencies installed:

```sh
node scripts/check-rust-timeline-ai.cjs
cargo test --locked --manifest-path rust/timeline-ai-core/Cargo.toml
cargo clippy --locked --all-targets --manifest-path rust/timeline-ai-core/Cargo.toml -- -D warnings
```

The differential check runs the Node contracts and the Rust parity example against synthetic data, including offset dates, unknown timestamps, quoted Unicode near byte limits, missing downloads and overlapping consent contexts. It captures summary requests through a local callback. Electron integration, a default backend switch and performance baselines remain subsequent migration work.
