# ADR: Mark as Spam, Block Sender & Cross-Account Blocked Senders Management

- **Date**: 2026-12-09
- **Status**: Accepted (Issue #1144, Slices SB-1, SB-2, SB-3)

## Context

Users needed a unified workflow to mark unwanted mail as spam (or restore misclassified mail with `Not spam`), optionally block future mail from the sender, and manage blocked senders across Gmail, Outlook, and IMAP accounts without touching new IPC channels, `preload.js`, or adding OAuth scopes.

## Decision

1. **Reuse existing IPC & `morrow-mail-rules` with provenance isolation**:
   - **Gmail API (`mail_transport == "gmail_api"`)**: `Mark as spam` / `Not spam` calls `mail:modifyMessageLabels` (`+SPAM` / `-INBOX` and `-currentRemovableLabelId`, never removing `__gmail_all__`, `SENT`, `DRAFT`, `TRASH`; `Not spam` restores `+INBOX -SPAM`). Single-step status-bar Undo restores the prior labels.
   - **Outlook (IMAP XOAUTH2) & IMAP**: `Mark as spam` / `Not spam` calls `mail:moveToFolder` with `targetWellKnown: "junkemail"` (or `"inbox"`), backed by real IMAP `UID MOVE` and settled `mail_actions` receipts (`mail:undoRemoval` supported). If an IMAP server has no `junkemail` folder, the UI and host return a non-destructive `no_junk_folder` notice and never fall back to Trash or permanent deletion.
   - **Block Sender (`kind: "block_sender"`)**: Reuses `mail:listInboxRules`, `mail:saveInboxRule`, `mail:deleteInboxRule`, and `mail:grantRules`. Provenance is tracked in `blocked_sender_rules` and exposed via `rule.kind = "block_sender" | "general"`, preventing accidental deletion of custom Inbox Automation rules.
2. **Modular renderer architecture (`renderer/spam-block.{js,css}`)**:
   - All spam/block normalization, self-block checks, confirmation dialogs, reader/context actions, and the `Email Brain → Blocked Senders` pane live in `renderer/spam-block.js` (zero `innerHTML`, `createElement` + `textContent` + `replaceChildren` only), keeping `renderer/app.js` integration minimal.
   - Independent reader windows (`?role=reader`) allow `Mark as spam` / `Not spam` on the seeded message only and hide `Block sender…` and the block-sender checkbox, preserving the `Window::Main`-only boundary for `mail:*InboxRule`.

## Consequences

- Zero new IPC channels, zero `preload.js` or `ipc-dispatcher` changes, and zero new OAuth scopes.
- `Blocked Senders` (`#brain-tab-blocked`, `#blocked-senders-open`) operates cleanly alongside `#brain-tab-rules` (`Automation`) while preventing general automation rules from appearing in or being deleted from `Blocked Senders`.
