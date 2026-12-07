# Standalone Rust AI assistant core

**Status:** Proposed

Part of #874.

## Decision

Keep a Safe Rust library in `rust/ai-assistant/` for the first offline slice of AI consent, Email Brain cadence, Agent skills and Timeline. The desktop can integrate it after the remaining host contracts are covered. The library uses a disposable profile directory and relies on its caller for time, mailbox views and provider execution.

- AI consent follows `host/ai-consent.js`. Manual work uses `core`, `timeline` or `case`. Background work needs explicit opt-in for the current target and uses `core`. A trusted adapter assigns a stable opaque target ID and changes it for any endpoint, model, account or credential change. Connection revisions, readiness changes and revocation invalidate outstanding consent stamps. The adapter must derive manual admission from an explicit user action and never expose stamps or authority-bearing entry points to an untrusted renderer.
- Email Brain uses the daily, weekly and manual cadence in `host/brain-refresh-policy.js`. Automatic work records its attempt before admission. Interval Agent jobs advance their slot before admission and share a single active slot with a manual run of the same skill. Agent output keeps the named fields and clips lengths and lists. Draft account identities and allowed message references come from mailbox context. Rust accepts string fields and clips at complete Unicode scalars where JavaScript may coerce values or split a surrogate pair.
- Timeline binds a one-use capture to its owner, reviewed sources, expiration and consent. The caller retains capture options and provides a current revision that covers account and source changes. Case generation requires explicit review. Timeline assembles semantic fields over ordered mail metadata and checks the source pairs and coverage before returning a document and completion receipt. The adapter must still enforce the complete portable schema, Case search and report validation, prompt budgets and source metadata validation, and save before publishing completion.
- Suspend closes admission while jobs already admitted can settle. Resume reopens admission. A cancelled job keeps its slot until its owner settles it. Check authorization and current source revision before sensitive work and output publication. The adapter owns cancellation of I/O and operation deadlines. The core creates no threads or timers and does not replay pending jobs after restart.

The standalone settings file uses a single writer lock and temp-file replacement. It contains cadence, scheduling cursors and an opaque consent grant. If persistence fails, the caller must surface the error and retry before relying on the write across restart. If revocation fails, admission is closed in the current process and a successful retry must precede restart. Keep the file inside a trusted application-owned directory. Existing JavaScript profiles and consent records require a separately reviewed migration.

## Verification

Run `node scripts/check-rust-ai-assistant.cjs`, `cargo test --locked --manifest-path rust/ai-assistant/Cargo.toml` and `cargo clippy --locked --manifest-path rust/ai-assistant/Cargo.toml --all-targets -- -D warnings`. The paired check runs Node host code with synthetic mail and completion output, then exercises the Rust library independently. It compares the scope matrix, persistence and interval/cadence behavior, Agent payload, suspend/drain/resume and Timeline output and receipt. Tests use disposable storage and make no LLM or mailbox API requests.

The JS-to-Rust desktop bridge, Brain persona distillation, Agent cron and provider reads or writes, Timeline search and full validation, Windows execution and migration of live profiles require separate verification.
