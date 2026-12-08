# Legacy `morrow-mail` Profile Selection and In-Place `MORROWJ1` Cutover

Fixes [#1109](https://github.com/Coke1120/Morrow-Mail/issues/1109).

## Context

Electron `v1.0.x` releases used top-level package name `"morrow-mail"` (`~/Library/Application Support/morrow-mail` on macOS, `%APPDATA%\morrow-mail` on Windows), while the Rust desktop runtime defaults to `"Morrow Mail"`. When upgrading from `v1.0.x`, the first launch of `v2.1.1` created a fresh `"Morrow Mail"` directory containing only shell/runtime artifacts (`window-state.json`, `webview2-ebwebview/`, `morrow-instance.*`), hiding existing mailboxes.

In addition, Electron `v1.0.x` persisted acknowledged transactions to `MORROWJ1` journals (`mail.sqlite.journal` / `mail.sqlite.journal.pending`) and a working copy (`mail.sqlite.live`) without performing an exit-time checkpoint, whereas `LiveCore` rejects mailbox reads whenever non-empty `.journal*` or `.live`/`.tmp` sidecars exist.

## Decision

1. **Two-tier positive-marker default directory selection (`morrow-desktop-runtime::paths`)**
   - Preserve `paths::resolve` signature and parity behavior, explicit `MORROW_USER_DATA` / `MORROW_MAIL_DIR` / `MORROW_AI_CONFIG_DIR` overrides, and Windows `PORTABLE_EXECUTABLE_DIR\morrow-portable-data` precedence.
   - Classify standard (`Morrow Mail`) and legacy (`morrow-mail`) directories into `ProfileDataRank` (`EmptyOrShellOnly = 0`, `SubstantiveConfig = 1`, `MailboxDb = 2`) using only regular, non-symlink, non-reparse, single-link files (treating `window-state.json`, `reader-window-state.json`, `webview2-ebwebview/`, `morrow-instance.*`, and `preload.mjs` as rank 0).
   - Select `morrow-mail` in place only when `legacy_rank > standard_rank` (ties keep `Morrow Mail`), avoiding multi-gigabyte file copies or moves. Fail closed if `legacy_dir` is a symlink or Windows reparse point while `standard_dir` is below `MailboxDb`.

2. **In-place `MORROWJ1` checkpoint settlement (`morrow-mail-storage::settle_legacy_checkpoint`)**
   - On `DefaultUser` startup with `!smoke` (never in `SandboxedTemp` or `--smoke` / `--default-live-smoke`), run `settle_legacy_checkpoint` before `LiveCore` opens IPC reads.
   - Fast path (`0 ms`) returns `NoOp` when all 10 legacy sidecars are absent.
   - When sidecars exist, validate non-symlink/non-reparse single-link files, acquire an exclusive `morrow-storage.lock` (`O_NOFOLLOW` / `0o600` on Unix, `FILE_FLAG_OPEN_REPARSE_POINT` + `share_mode(0)` on Windows), remove disposable `.live*`/`.tmp*` working copies first (detecting active Windows writers via sharing violations and freeing disk space), then stream `.journal.pending` (strict EOF) and `.journal` (EOF torn tail permitted) directly into `mail.sqlite` in 256-frame / 16 MiB `BEGIN IMMEDIATE ... COMMIT` batches under `SQLITE_OPEN_NOFOLLOW`, `SQLITE_DBCONFIG_DEFENSIVE`, `trusted_schema=OFF`, `journal_mode=DELETE`, `synchronous=FULL`, `foreign_keys=ON`, and the `morrow-mail-storage` SQLite authorizer.
   - Remove `.journal.pending` / `.journal` only after `db.close()` succeeds. On corruption, checksum mismatch, gap, `>64 MiB` frame, or lock failure, roll back the active transaction, leave `.journal*` untouched, record a sanitized `storage.replay` debug line, and let `LiveCore`'s sidecar gate fail closed on mailbox reads without crashing the window.
