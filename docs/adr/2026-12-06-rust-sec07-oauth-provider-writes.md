# ADR: Rust SEC-07 OAuth PKCE/Refresh and Fail-Closed Provider Writes Engine

- Date: 2026-12-06
- Status: Accepted (Wave 1 Slice `S4`, part of `#874`)
- Scope: `rust/mail-client/**`, `rust/mail-engine/**`, `rust/mail-rules/**`
- Related: `docs/OAUTH.md`, `docs/adr/ADR-rust-security-review.md` (`SEC-07`), `docs/adr/ADR-rust-cutover-readiness.md`

## Context

Gate 5 security review (`SEC-07`) identified four high-risk areas where naive Rust ports of Electron host mail logic could lose tokens, mix provider audiences, duplicate external mutations, or leak credentials into logs:

1. OAuth loopback callback, PKCE, and Microsoft Outlook vs Graph / Google client-binding isolation.
2. Async credential commit races across OS secret storage and SQLite account incarnations.
3. Ambiguous write failures across Gmail REST, Microsoft Graph, SMTP, IMAP, and ManageSieve.
4. Credential or raw provider payload leakage in error formatting and structured logs.

## Decision

Implement the SEC-07 guarantees across four layered modules inside the existing three Rust mail crates without adding crates, modifying `Cargo.toml`/`Cargo.lock`, using `unsafe`, or spawning external processes (`Command::new`):

### Layer 1 — OAuth PKCE, Loopback Listener, and Resource Isolation (`morrow_mail_client::oauth_flow`)

- Enforces PKCE `S256` challenge derivation (`SHA-256` + unpadded base64url) and validates state (`MIN_STATE_LEN = 22`) and verifier bounds (`43..=128`).
- Binds `LoopbackCallbackServer` strictly to `127.0.0.1:0` with exact path matching against the four registered callback paths (`/api/oauth/{google,microsoft}/callback`, `/api/calendar-oauth/{google,microsoft}/callback`). Noise requests or mismatched `state` callbacks receive HTTP 400 and never abort the wait.
- Enforces secret slot partitioning (`<account_id>`, `<account_id>:bundle`, `<account_id>:calendar`), rejects mixed Microsoft Outlook IMAP/SMTP + Graph scopes, validates JWT `aud` claim against `ResourceTarget` before outbound use, tracks Google `googleClientId` binding with an RAII `GoogleClientLease`, refreshes tokens 60 seconds early (`EXPIRY_MARGIN_MS`) while preserving existing `refresh_token` when omitted by the provider, and caps explicit IMAP OAuth login retries at 1 (`ImapLoginRetry`).

### Layer 2 — Dual-Store Commit Compensation and Guarded Token Supplier (`morrow_mail_engine::credential_commit`)

- `InFlightCredentialReads` coalesces concurrent reads by `(slot_id, incarnation, credential_revision)` without retaining completed plaintext secrets (`cached_count() == 0`) and supports immediate `invalidate_slot`.
- `revalidate_after_wait` aborts whenever `account_id`, `incarnation`, `login_type`, `credential_revision`, or `google_client_id` changes after waiting. `verify_profile_email` blocks cross-account token rebinding.
- `commit_with_compensation` writes the OS secret store first, commits SQLite synchronously, and compensates the secret store in reverse on SQLite failure (`Committed`, `Compensated`, or `UncertainReconnectRequired`).
- `execute_http_with_guarded_token` allows at most one durable token refresh + replay for idempotent `GET` on HTTP `401`; mutating methods never replay and treat disconnect/timeout/`408`/`5xx` as `UnknownMutation`.

### Layer 3 — Intent Journaling and Fail-Closed Provider Writes (`morrow_mail_rules::confirmed_writes`)

- `IntentJournal` records `MORROWJ1` magic-framed intents (`request_id`, `account_id`, `op`, SHA-256 payload digest) prior to network writes and quarantines any `Unknown` mutation in `UnknownQuarantine` to block automatic retries and `requestId` reissues.
- Fail-closed executors verify explicit provider receipts over `127.0.0.1`:
  - **Gmail API / Microsoft Graph HTTP**: requires HTTP `2xx` and receipt `id` (or explicit `202`/`204` confirmation for Graph send/delete); post-write disconnects, `408`/`429`/`5xx` become `MutationState::Unknown`.
  - **SMTP**: requires `220` -> `EHLO` -> `AUTH PLAIN` (`235`) -> envelope `250` -> `DATA` (`354`) -> `.` -> `250` queued receipt; post-DATA failure/disconnect becomes `Unknown`.
  - **IMAP**: requires tagged `A002 OK` (capturing `APPENDUID`/`COPYUID` when present); post-write disconnect or non-OK becomes `Unknown`.
  - **ManageSieve**: defaults to RFC 5804 port `4190`, reads greeting with unbuffered I/O before `STARTTLS` so no post-TLS bytes are consumed into userspace buffers, re-reads fresh post-TLS capabilities (`vacation` required), checks `LISTSCRIPTS` and returns `409 sieve_active_conflict` cleanly if any foreign active script exists, writes/activates/reads back `"morrow-vacation"`, and never falls back to local auto-replies.

### Layer 4 — Redacted Diagnostics (`morrow_mail_client::redacted_diag`)

- `RedactedError` stores only `SafeErrorCode`, `SafeOp`, HTTP status, `retryable`, allowlisted provider code, and `retry_after_ms`. Custom `Debug`, `Display`, and `Serialize` omit tokens, headers, emails, and free-form upstream bodies. `contains_secret_material` verifies output hygiene in tests.

## Verification

- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked` across `rust/mail-client`, `rust/mail-engine`, and `rust/mail-rules` (total new unit tests: 5 across the three crates).
- `node scripts/check-rust-mail-client.cjs`, `node scripts/check-rust-mail-engine.cjs`, and `node scripts/check-rust-mail-rules.cjs`, extended with real `127.0.0.1:0` loopback TCP/HTTP/SMTP/IMAP/ManageSieve verification suites (no real accounts, no external network, Decision `D4`).
- `node scripts/check-rust-security-invariants.cjs` and `node scripts/check-rust-cutover-readiness.cjs`.
