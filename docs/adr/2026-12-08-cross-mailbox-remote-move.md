# Sticky Default Move, Gmail Single-Label Removal, and IMAP Connected Move

Date: 2026-12-08 (Issue #1127)

## Context

The 2026-11-06 cross-mailbox transfer ADRs ([verified copy](2026-11-06-verified-mailbox-copy.md) and [gated Gmail source move](2026-11-06-gated-gmail-source-move.md)) defaulted the transfer modal to `copy`, forced `mode` back to `copy` on connected-mailbox selection, restricted connected `Move` to Gmail API sources using a second confirmation dialog to call `messages.trash` across all labels, and left `mailbox-transfer` wired to synthetic HTTP stubs rather than live Gmail API / IMAP readback and single-label modification.

## Decisions

1. **Sticky default `Move` with `Copy` fallback and single confirmation**:
   - Opening `Move / Copy to other mailbox…` (or `Local Folders…` in the main window) for remote sources defaults to `mode = "move"`.
   - Switching destination accounts (between `Local Folders` and connected mailboxes) preserves `mode = "move"` instead of snapping back to `"copy"`.
   - The `Action` dropdown retains `"copy"` for `Local Folders` sources, IMAP servers lacking `RFC 6851 MOVE`, non-removable Gmail views (`All Mail`, `Sent`, `Trash`, `Drafts`, `Spam`), or explicit copy intent.
   - Connected `Move` uses a single explicit Move confirmation dialog before executing destination-first `Copy` + complete readback verification followed by source removal.

2. **Gmail single-label removal and non-removable view protection**:
   - After complete destination write and readback verification (both `Local Folders` and connected mailboxes), Gmail API sources remove only the active source Gmail label (`POST .../users/me/messages/{id}/modify` with `removeLabelIds: [sourceLabelId]`) and verify via `format=metadata` readback that the source label is removed and `TRASH` was not added. All other labels and `All Mail` are preserved.
   - Local `mail.sqlite` updates only `gmail_messages.labels_json`, deletes only the moved `folder_path` projection row from `messages` (preserving other label rows and `All Mail`), and recomputes `folders.total` and `folders.unread` in the same transaction.
   - Gmail views without a single removable source label (`All Mail`, `Sent`, `Trash`, `Drafts`, `Spam`) disable `Move` (retaining `Copy`) and never fall back to `messages.trash`.

3. **IMAP connected `Move` (`RFC 6851 UID MOVE`)**:
   - Connected `Move` is unlocked for IMAP sources (custom IMAP, Outlook IMAP, Yahoo IMAP, legacy Gmail IMAP) when the server advertises `MOVE` capability and a separate `Trash` (`deleteditems`/`trash`) folder exists.
   - `EXPUNGE` and `STORE +FLAGS (\Deleted)` fallbacks remain strictly prohibited.
   - Note on TLS IMAP transport in `morrow-mailbox-transfer`: `morrow-mailbox-transfer` executes live HTTPS Gmail API calls via `reqwest` (`rustls-tls`) and loopback/plaintext IMAP (`CAPABILITY`, `SELECT`, `UID FETCH BODY.PEEK[]`, `APPEND`+`APPENDUID`, `UID MOVE`) via `std::net::TcpStream` without modifying `Cargo.lock` or `handlers.rs`; live TLS IMAP cross-mailbox transfer remains gated until `handlers.rs` injects `mail-engine` TLS transport.

4. **Strict window and WebView IPC boundary preservation**:
   - Transfer IPC channels (`mail:transferToLocal`, `mail:crossMailboxCopy`, `mail:crossMailboxMove`) remain `Window::Main`-only; `renderer/app.js` hides the `Local Folders…` button when `isReaderWindow()` is true.
   - `DEFAULT_MAX_PAYLOAD_BYTES = 4096` in `ipc-dispatcher` and `LARGE_PAYLOAD_CHANNELS` in Windows `preload.js` remain unchanged; `renderer/app.js` chunks multi-message `destinations`, `capabilities`, `review`, and `move` payloads to `<= 3800` UTF-8 bytes per IPC request.

## Supersession and Inheritance

- Supersedes the 2026-11-06 restrictions in [2026-11-06-gated-gmail-source-move.md](2026-11-06-gated-gmail-source-move.md) regarding copy-then-two-prompt `messages.trash` across all labels and the Gmail-API-only connected `Move` lock.
- Inherits all destination-first write, complete readback verification, CSPRNG review/receipt binding, SQLite `SQLITE_OPEN_NOFOLLOW` + `trusted_schema=OFF` hardening, and non-replayable recovery journal guarantees from [2026-11-06-verified-mailbox-copy.md](2026-11-06-verified-mailbox-copy.md).
