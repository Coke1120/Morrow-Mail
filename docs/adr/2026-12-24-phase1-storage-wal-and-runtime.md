# ADR: Phase 1 Storage Engine, Controlled WAL, Unified Runtime, and Shared FS Guard

- **Date:** 2026-12-24
- **Status:** Approved (Option B — Decisions D1–D3)
- **Baseline:** `dev@bd28cdb701ea1344c67d1ddcbfffae8b4a1d8584`
- **Target Branch:** `dev`

## Context

After the native Rust cutover and hardening wave through `#1539`, three structural bottlenecks remain across the 44 independent Rust crate manifests under `rust/`:

1. **Fragmented filesystem and SQLite open guards (25 crates / 39 files):** Hand-rolled `O_NOFOLLOW`, `nlink == 1`, `0o600`/`0o700`, Windows reparse-point, verbatim UNC normalization, and SQLite sidecar checks have drifted across crates (e.g., missing `O_NONBLOCK` against FIFO hangs, Windows NTFS `number_of_links() == 1` only in `attachment-store`, inconsistent `DELETE_PENDING` backoff).
2. **Contended `DELETE`-mode SQLite opens across 12 in-process crates:** Under `Backend::Live`, all 12 `mail.sqlite` readers/writers already run inside the single desktop process (`mbox-archive` and `bot-server` are statically linked libraries; `morrow-mcp-native` talks over loopback HTTP; external fixture binaries run only in `Backend::Fixture`), yet each crate independently opens `mail.sqlite` with `ensure_delete_journal_mode`, causing reader/writer lock contention and double `fsync` amplification.
3. **Scattered Tokio runtimes and HTTP pools (21 in-process `tokio::runtime::Builder` sites, 16+ `reqwest::Client::builder()` sites):** Per-call ephemeral runtimes and uncoordinated background reactors compete with foreground mail opens and lack a unified cancellation tree.

## Decisions (Option B)

### D1 — Keep Independent Per-Crate `Cargo.lock` Layout with Zero New External Crates

- Retain the existing per-crate `Cargo.lock` layout (no root Cargo workspace) to preserve `check-rust-packaging-audit.cjs` and `check-rust-cutover-readiness.cjs` invariants.
- Introduce two `#![forbid(unsafe_code)]` internal crates with **zero new third-party dependencies** (reusing only audited crate versions already pinned in the repository):
  - `rust/fs-guard` (`morrow-fs-guard`, Wave 1 `P1-W1-A`): single authoritative filesystem and SQLite open-guard library.
  - `rust/storage-core` (`morrow-storage-core`, Wave 2 `P1-W2-A`): dual-priority single-writer actor (`Foreground` > `Background`), `1 + 4` MVCC read pool, `JournalPolicy`, and post-commit `DomainMutation` stream.
- Wire downstream `Cargo.toml`/`Cargo.lock` edges once in `P1-W2-A` so Wave 3–4 crate migrations modify `.rs` files only without `Cargo.lock` conflicts.

### D2 — Controlled `LiveWal` Runtime with Clean-Shutdown `DELETE` At-Rest Settlement

- **Local disks (`JournalPolicy::LiveWal`):** Run `PRAGMA journal_mode = WAL`, `synchronous = NORMAL`, `wal_autocheckpoint = 1000`, and `journal_size_limit = 67108864` with idle `PASSIVE` checkpoints.
- **UNC / network paths (`JournalPolicy::LiveDeleteFallback`):** Automatically fall back to `DELETE` + `synchronous = FULL` via `morrow_fs_guard::is_unc_or_network_path` while keeping single-writer serialization.
- **Clean shutdown and update quiescence:** Close read-pool slots, run `PRAGMA wal_checkpoint(TRUNCATE)`, and settle back to `journal_mode = DELETE` (`[1, 1]` header, zero `-wal`/`-shm` sidecars) for offline backup and downgrade compatibility. Crash restarts verify sidecar safety and replay WAL automatically.
- **Rollout safety:** Waves 3–4 consolidate all 12 crates onto `MailDbEngine` in `LiveDeleteFallback` mode; Wave 5 (`P1-W5-A`) flips `LiveWal` in a single revertible commit.

### D3 — Preserve External `Backend::Fixture` Helper Binary Boundary

- Keep packaged fixture helper binaries (`morrow-template-list`, `morrow-local-folder-list`, `morrow-cached-mail-page`, `morrow-startup-upgrade-fixture`) intact for synthetic `[1, 1]` fixture verification and zero NSIS/codesign packaging churn; migrate them onto `morrow-fs-guard` in Wave 2 (`P1-W2-B`).

## Security Invariants (`morrow-fs-guard`)

- `#![forbid(unsafe_code)]` enforced by `scripts/check-rust-security-invariants.cjs`.
- **Unix:** `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, `lstat`↔`fstat` `(dev, ino)` equality, `nlink == 1`, `0o600` files / `0o700` private dirs with `uid == current_uid`, deferred-truncate (`set_len(0)` only after identity verification), and CSPRNG (`getrandom`) atomic writes (`create_new` -> `write_all` -> `sync_all` -> `rename` -> parent dir `sync_all`) with identity-checked `TempFileGuard` cleanup on `Drop`.
- **Windows:** `FILE_FLAG_OPEN_REPARSE_POINT` (`+ FILE_FLAG_BACKUP_SEMANTICS` for dirs), `winapi_util::file::information` rejecting `FILE_ATTRIBUTE_REPARSE_POINT` and verifying NTFS `number_of_links() == 1` and `(volume_serial_number, file_index)` identity, plus case-insensitive `strip_windows_verbatim` (`\\?\UNC\` / `\\?\unc\` -> `\\server\share`) and `is_unc_or_network_path`.
- **SQLite (`feature = "sqlite"`):** `open_sqlite_guarded` verifies canonical parent dir, main DB file, and sidecars (`-wal`, `-shm`, `-journal`, `.journal`, `.journal.pending`, `.live`, `.tmp`) with bounded `10..50ms` (up to `5s`) Windows `DELETE_PENDING` retry, opens with `SQLITE_OPEN_NOFOLLOW | SQLITE_OPEN_NO_MUTEX`, and enforces `SQLITE_DBCONFIG_DEFENSIVE = true`, `PRAGMA trusted_schema = OFF`, `PRAGMA temp_store = MEMORY`, and `busy_timeout`.

## Rollout Waves

- **Wave 1:** `P1-W1-A` (`morrow-fs-guard` + ADRs + `check-rust-fs-guard.cjs`) & `P1-W1-B` (`ipc-dispatcher` `CancelToken` tree + `SpokeHost` seam).
- **Wave 2:** `P1-W2-A` (`morrow-storage-core` + downstream `Cargo.toml`/`Cargo.lock` pre-wiring) & `P1-W2-B` (standalone CLI crates onto `morrow-fs-guard`).
- **Wave 3:** `P1-W3-A` (`desktop-runtime` `AppRuntime` + `MailDbEngine` in `LiveDeleteFallback`), `P1-W3-B` & `P1-W3-C` (spoke batches onto `morrow-fs-guard` & `AppRuntime`).
- **Wave 4:** `P1-W4-A`, `P1-W4-B`, `P1-W4-C` (remaining `mail.sqlite` crates consolidated onto `MailDbEngine`).
- **Wave 5:** `P1-W5-A` (enable `LiveWal`, wire post-commit `fts_sync`/`RecipientIndex`, dual-platform launcher guard cleanup, and high-concurrency crash-recovery gate).
