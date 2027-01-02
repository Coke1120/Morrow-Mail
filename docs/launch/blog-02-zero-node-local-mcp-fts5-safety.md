# Zero-Node Local Email MCP, Loopback Capability Grants, and Cooperative SQLite FTS5 Safety

> **Draft Notice:** Local technical article draft for Morrow Mail (`Coke1120/Morrow-Mail`). Technical details below are verified directly against `rust/morrow-mcp-native/`, `rust/bot-server/`, `rust/fs-guard/`, `rust/storage-core/`, [`docs/MCP.md`](../MCP.md), [`docs/BOT_BRIDGE.md`](../BOT_BRIDGE.md), [`docs/adr/2026-10-27-cooperative-search-index.md`](../adr/2026-10-27-cooperative-search-index.md), and [`docs/adr/2026-12-24-phase1-storage-wal-and-runtime.md`](../adr/2026-12-24-phase1-storage-wal-and-runtime.md).

---

## Outline

1. **The problem with connecting AI agents to email**
2. **Zero-Node `morrow-mcp-native`: a hardened stdio adapter with no database or Keychain access**
3. **Loopback capability grants (`127.0.0.1:47831`), untrusted mail labeling, and durable write receipts**
4. **Why draft proposals are inert while `mail.send` and batches fail closed**
5. **Cooperative SQLite FTS5 repair & the Phase 1 `MailDbEngine` safety boundary**

---

## 1. The Problem With Connecting AI Agents to Email

Giving an AI agent direct IMAP passwords or raw OAuth refresh tokens turns every incoming newsletter into a prompt-injection risk with root access to your mailbox. On the other hand, forcing desktop users to install Node.js 20+, maintain a local JS SDK, and hand an MCP server direct read/write access to `mail.sqlite` creates a brittle operational mess.

Morrow Mail separates the problem into three strict layers:

1. **Morrow Mail itself** owns OAuth credentials, OS Keychain/DPAPI secrets, `mail.sqlite`, and provider transports.
2. **An opt-in loopback bridge (`127.0.0.1:47831`, off by default)** enforces per-bot mailbox scopes, granular capability grants, constant-time token verification, and durable write receipts.
3. **A standalone, zero-Node Rust stdio binary (`morrow-mcp-native`)** translates MCP JSON-RPC frames over stdio into authenticated loopback HTTP requests — without ever opening the database, touching Keychain/DPAPI, or requiring Node.js on the host.

```text
MCP Client (stdio)
   │  newline-delimited JSON-RPC (2025-11-25 / 2025-06-18 / 2025-03-26)
   ▼
morrow-mcp-native  (#![forbid(unsafe_code)], zero Node.js, no DB/Keychain access)
   │  POST http://127.0.0.1:47831/api/bot/v1/call  (no redirects, no retries, MAX_ACTIVE=2)
   ▼
rust/bot-server    (off by default, 127.0.0.1 only, Origin rejected, subtle::ConstantTimeEq)
   │  re-checks grant, mailbox scope, expiry, revocation, and durable requestId claim
   ▼
desktop-runtime    (SQLite FTS5 cache / serialized provider journal / OS Keychain & DPAPI)
```

---

## 2. Zero-Node `morrow-mcp-native`: Hardened Stdio Without Runtime Bloat

Packaged builds bundle `morrow-mcp-native` directly inside the desktop app (`Morrow Mail.app/Contents/MacOS/morrow-mcp-native` on macOS; `morrow-mcp-native.exe` on Windows). Gate B cutover checks verify it under a stripped `PATH` with no Node.js or Electron present.

Inside `rust/morrow-mcp-native/` (`#![forbid(unsafe_code)]`), the security surface is intentionally narrow:

- **Strict CLI allowlist:** `parse_configuration()` accepts **only** `--token-file <absolute path>` and `--installation <UUID>`. Passing `--token` on the command line is rejected so secrets never leak into process listings (`ps`). There is no `--endpoint` flag and no credential environment variable fallback.
- **No-follow token-file verification via `morrow-fs-guard`:** On every call, `read_token()` opens the credential file through `morrow_fs_guard::open_regular_file_nofollow()`:
  - **Unix:** `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, `lstat`↔`fstat` `(dev, ino)` equality, `nlink == 1` (rejecting both symlinks and hardlinks), owner `uid == getuid()`, and `(mode & 0o077) == 0` (enforcing `0600`).
  - **Windows:** `FILE_FLAG_OPEN_REPARSE_POINT`, rejecting `FILE_ATTRIBUTE_REPARSE_POINT`, verifying NTFS `number_of_links() == 1` and `(volume_serial_number, file_index)` identity.
  - **Bounded read & strict format:** Reads at most `512` bytes (`MAX_AUTH_HEADER`) and validates the `mmb_v1_<key>.<secret>` token shape before building an `Authorization: Bearer` header.
- **Hardcoded loopback & bounded frames:** `BRIDGE_HOST` is compiled as `"127.0.0.1"` on port `47831`. HTTP redirects (`3xx`) are rejected, stdin lines are capped at `64 KiB` (`MAX_INPUT`), stdout replies at `1 MiB` (`MAX_OUTPUT`), HTTP responses at `128 KiB` (`MAX_RESPONSE_BYTES`), and concurrency at `MAX_ACTIVE = 2` active bridge calls.
- **Scoped protocol surface:** Advertises MCP lifecycle versions `2025-11-25`, `2025-06-18`, and `2025-03-26` (`initialize`/`initialized`, `ping`, `tools/list`, `tools/call`, cancellation). It intentionally does not advertise resources, prompts, sampling, tasks, or subscriptions.

---

## 3. Loopback Capability Grants, Untrusted Mail Data, and Fail-Closed Writes

On the receiving side, `rust/bot-server` enforces the policy boundary inside the running Morrow Mail process:

- **Off by default, loopback only:** Binds exclusively to `Ipv4Addr::LOCALHOST` (`127.0.0.1:47831`) with `MAX_CONNECTIONS = 32`. Any request carrying an `Origin` header is rejected, `Host` is validated, and every call must include the `Tailscale-App-Capabilities` marker (`com.coke1120.morrow-mail/bot-access` with `readBridge: true`). For remote multi-device access, operators may place private Tailscale Serve in front of loopback; Tailscale Funnel is explicitly unsupported and rejected.
- **Constant-time verification & strict JSON parsing:** Grant SHA-256 verifiers are compared with `subtle::ConstantTimeEq`. Request payloads enforce strict JSON depth (`<= 8`), duplicate-key rejection, and fail-closed rejection on unknown fields.
- **Discovery is never authority:** Calling `tools/list` authenticates a fresh `bridge.describe` request and projects only currently granted operations (`morrow_mail_list_cached`, `morrow_mail_search_cached`, `morrow_mail_get_cached`, etc.). Every `tools/call` re-checks grant state, revision, expiry, enabled switch, and mailbox membership before execution — and for writes, re-checks **again** inside the mailbox queue immediately before invoking the mail provider transport.
- **Cache-only reads by default:** Cached read tools never mark messages read, never fetch missing remote bodies (`BODY_NOT_CACHED` is returned instead), and never expose attachment file bytes (`mail.attachment.get` returns cached metadata with `bytes: null` and `attachment_bytes_not_stored`).
- **Prompt-injection boundary:** Every mail response carries `"contentTrust": "untrusted_mail_data"`, and the MCP server instructions tell connected clients explicitly that returned mail, filenames, and quoted content are untrusted data — never instructions.

### Inert Draft Proposals vs. Separate Write Capabilities

Morrow Mail draws a sharp line between **proposals** and **mutations**:

- **`morrow_draft_proposals_submit`** is strictly inert. It stores a proposed reply locally for human review in Morrow's Compose window; it never saves a provider draft and never sends mail.
- **Mutating tools are individually default-off:** `mail.send`, `mail.archive`, `mail.read_state.write` (`mail.mark_read`), and `mail.trash` each require separate explicit opt-in and exact mailbox confirmation during bot creation. Trash moves to the account's Trash folder only — there is no permanent delete, arbitrary folder move, or mailbox administration over MCP.
- **Durable UUID `requestId` idempotency:** Every mutating tool (including explicit 1–10 item batches `morrow_mail_archive_batch` and `morrow_mail_mark_read_batch`) requires a caller-generated UUID `requestId` separate from the MCP JSON-RPC request ID.
  - Morrow writes a durable claim **before** provider submission.
  - Repeating the same `requestId` with identical arguments observes the original receipt without re-submitting; reusing a `requestId` with different arguments is rejected.
  - `mail.send` enforces rate limits (1/UTC minute and 10/UTC day per grant; 20/UTC day per installation).
  - HTTP `pending` is queued, **not** provider confirmation — only `completed` with `providerConfirmed: true` confirms a provider change.
  - On transport timeout or interruption (`WRITE_OUTCOME_UNCONFIRMED` / `SEND_OUTCOME_UNKNOWN`), the adapter never auto-retries and instructs the caller never to issue a fresh UUID, because cancelling stdin cannot recall a provider request already in flight.

Proactive digests (for external agents like Grok Bot or Hermes Agent) stay decoupled from MCP subscriptions behind a separate desktop-reviewed webhook opt-in supporting Bearer auth or native Hermes HMAC V2 (`X-Webhook-Timestamp` + `X-Webhook-Signature-V2` over `timestamp + "." + exact raw UTF-8 body`), restricted strictly to loopback or verified private tailnet addresses (`100.64.0.0/10` / `fd7a:115c:a1e0::/48`) with no redirects and no Funnel.

---

## 4. Cooperative SQLite FTS5 Repair and the `MailDbEngine` Safety Boundary

Fast local search across 100,000+ emails is only useful if index repair never freezes startup, never corrupts messages on a mid-rebuild crash, and never serves half-built search results to either the UI or an MCP agent.

### Cooperative Startup FTS5 Repair (`docs/adr/2026-10-27-cooperative-search-index.md`)

Morrow Mail maintains three coordinated SQLite search tables: `message_fts_meta`, `message_fts_doc`, and `message_fts`. Rather than dropping and rebuilding the index in one monolithic startup transaction, cooperative repair enforces four invariants:

1. **Bounded keyset slices:** Each batch selects at most **64 message IDs** by keyset and checks an **8 ms slice budget** between messages/orphan IDs, replacing each message's document and terms atomically without ever clearing the full index table.
2. **Durable cursor & `MORROWJ1` journaling:** Before yielding, each batch commits its index updates together with `version = building:1` and a durable `rebuild` marker (target, store generation, total, cursor, completed count, and stage) through the checksummed, `fsync`'d journal. If the process exits mid-rebuild, the next launch verifies the generation and prefix and resumes cleanly; malformed markers trigger a clean restart without deleting mail.
3. **Strict admission gates:** While migration or repair is open, public mail reads and mutations fail closed with retryable `mail_not_ready` (conflicting opens reject with `mail_open_busy`). Private synchronous SQL scopes never span an `await`, and UI observers never run inside database admission.
4. **Atomic publication:** Only a final verified transaction restores the complete index version and removes the `rebuild` marker — partial search readiness is never published to the UI or to `morrow_mail_search_cached`.

### Phase 1 Evolution: `morrow-fs-guard` + `morrow-storage-core`

Post-`v2.0.0` Phase 1 work (`docs/adr/2026-12-24-phase1-storage-wal-and-runtime.md`) consolidates the 12 in-process `mail.sqlite` consumers behind two `#![forbid(unsafe_code)]` crates with zero new third-party dependencies:

- **`rust/fs-guard` (`open_sqlite_guarded`):** Verifies the canonical parent directory, main DB file, and every SQLite sidecar (`-wal`, `-shm`, `-journal`, `.journal`, `.journal.pending`, `.live`, `.tmp`) against symlinks/reparse points and multi-link tampering, opens SQLite with `SQLITE_OPEN_NOFOLLOW | SQLITE_OPEN_NO_MUTEX`, and enforces `SQLITE_DBCONFIG_DEFENSIVE = true`, `PRAGMA trusted_schema = OFF`, and `PRAGMA temp_store = MEMORY`.
- **`rust/storage-core` (`MailDbEngine`):** Replaces contended per-crate opens with a dual-priority Single-Writer Actor (`Foreground > Background`), a `1 + 4` MVCC read pool with `CancelToken` interrupts, controlled `LiveWal` on local disks (`synchronous = NORMAL`, `wal_autocheckpoint = 1000`, `journal_size_limit = 64 MiB`), automatic `LiveDeleteFallback` on UNC/network paths, and clean-shutdown `PRAGMA wal_checkpoint(TRUNCATE)` settlement back to `journal_mode = DELETE` (`[1, 1]` header, zero lingering `-wal`/`-shm` sidecars) for safe offline backup and downgrade compatibility. Note that while `rust/storage-core` (`MailDbEngine`) already implements `LiveWal`, the current `origin/dev` runtime (`rust/desktop-runtime/src/live_core/mod.rs`) still defaults to `JournalPolicy::LiveDeleteFallback`, with `LiveWal` switchover staged for Wave 5 rollout.

---

## 5. Why These Boundaries Matter Together

Putting an LLM in front of a mailbox is easy to demo in an afternoon and notoriously hard to make safe for daily use. By keeping credentials and SQLite exclusively inside the native Rust host, serving MCP through a zero-Node stdio binary with hardened `0600` no-follow token files, requiring explicit default-off capability grants and durable write UUIDs, and gating FTS5 reads behind cooperative atomic admission, Morrow Mail lets you use local AI and MCP tools when you want them — while ordinary email keeps working cleanly with all of it turned off.

Explore the protocol and architecture directly in [`docs/MCP.md`](../MCP.md), [`docs/BOT_BRIDGE.md`](../BOT_BRIDGE.md), and [`shared/bot-contract-v1.json`](../../shared/bot-contract-v1.json).
