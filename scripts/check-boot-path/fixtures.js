"use strict";

// Deadlines are in milliseconds. Zero runs fixtures without an outer deadline so
// Cargo cold builds on Windows/Linux CI never time out prematurely.
const windows = process.platform === "win32";

function mailbox(run) {
  run("check-reader-table-columns.js");
  run("check-mail-selection.js");
  run("check-folder-chips.js");
  run("check-favorite-folders.js");
  run("check-cross-mailbox-move-ui.js", 60_000);
  run("check-cross-mailbox-copy-ui.js", 60_000);
  run("check-message-context-menu.js");
  run("check-spam-block-ui.js");
  run("check-mail-shortcut-target.js");
  run("check-mail-delete-selection.js", 60_000);
  run("check-bot-send-confirm-ui.js");
  run("check-mail-list-layout.js", 60_000);
  run("check-google-onboarding-startup.js");
  run("check-google-onboarding.js");
  run("check-google-oauth-default-ui.js");
  run("check-account-settings.js");
  run("check-pdf-preview.js");
  run("check-find-smoothness.js");
  run("check-gmail-mail-api-ui.js");
  run("check-r10-w1-s2-ui-fixes.js");
  run("check-r11-w2-renderer-ui-fixes.js");
  run("check-1382-renderer-bugs.js");
  run("check-1391-renderer-bugs.js");
  run("check-stale-refresh-guard.js");
  run("check-draft-conflict-settings-fold.js");
  run("check-r15-w1a-attachment-preview-ux.js");
  run("check-mime-decode-rust.js", 0);
  run("check-rust-mail-protocol-parse.cjs", 0);
  run("check-rust-mail-storage.cjs", 0);
  run("check-rust-sqlite-fts.cjs", 0);
  run("bench-rust-baseline.cjs", 0, ["--check-digests"]);
  run("check-rust-mail-client.cjs", 0);
  run("check-rust-mail-engine.cjs", 0);
  run("check-rust-mailbox-state.cjs", 0);
  run("check-rust-mailbox-transfer.cjs", 0);
  run("check-rust-mail-rules.cjs", 0);
  run("check-rust-attachment-store.cjs", 0);
  run("check-rust-mbox-archive.cjs", 0);
  run("check-rust-zip-archive.cjs", 0);
}

function startup(run) {
  if (windows) run("check-rust-upgrade-rollback.cjs", 0);
  run("check-agent-card-view.js");
  run("check-agent-safety-review.js");
  run("check-agent-actions.js");
  run("check-agent-bot-drafts-sync.js", 15_000);
  run("check-send-previews.js");
  run("check-reply-history.js", 60_000);
  run("check-reply-selection.js");
  run("check-reader-local-time.js");
  run("check-reader-calendar-selection.js");
  run("check-ui-editor-feedback.js", 15_000);
  run("check-calendar-keyboard-followup.js", 15_000);
  run("check-r16-w3-calendar-fixes.js", 15_000);
  run("check-calendar-search.js", 15_000);
  run("check-compose-recipient-paste.js", 15_000);
  run("check-undo-sync-races.js", 15_000);
  run("check-unread-hold.js", 15_000);
  run("check-update-publisher.js", 0);
  run("check-release-preflight.js", 0);
  run("check-release-publication.js", 0);
  run("check-changelog.js", 0);
  run("check-rust-ipc-bridge.cjs", 0);
  run("check-rust-ipc-dispatcher.cjs", 0);
  run("check-rust-desktop-runtime.cjs", 0);
  run("check-rust-compose-reply.cjs", 0);
  run("check-rust-compose-assist.cjs", 0);
  run("check-rust-receipt-pdf.cjs", 0);
}

function integration(run) {
  // Release runners can exceed 30 s on the full-mailbox filter JS fixture.
  run("check-whole-mailbox-filter-renderer.js", 90_000);
  run("check-chatgpt-ui.js");
  run("check-unsubscribe-browser.js");
  run("check-mail-notifications-ui.js");
  run("check-bot-call-rust.cjs", 0);
  run("check-mcp-rust.js", 0);
  run("check-mcp-initialize-rust.js", 0);
  run("check-rust-agent-policy.cjs", 0);
  run("check-rust-ai-assistant.cjs", 0);
  run("check-rust-bot-mcp.cjs", 0);
  run("check-rust-bot-server.cjs", 0);
  run("check-rust-morrow-mcp-native.cjs", 0);
  run("check-rust-timeline-ai.cjs", 0);
}

module.exports = { mailbox, startup, integration };
