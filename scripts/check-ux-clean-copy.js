"use strict";

const assert = require("assert");
const fs = require("fs");
const path = require("path");

const root = path.resolve(__dirname, "..");
const html = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8");
const css = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8");

// 1. Removed engineering-manual prose wall IDs must stay absent.
const removedProseIds = [
  "search-dates-help",
  "local-search-help",
  "search-rebuild-help",
  "recipient-filter-help",
  "timeline-search-help",
  "timeline-focus-help",
  "timeline-limits-help",
  "sidebar-identity-help",
  "pref-agent-read-done-help",
  "agent-learned-help",
  "mail-notification-preview-help",
  "sync-horizon-help",
  "runtime-paging-help",
  "pref-undo-help",
  "pref-schedule-delay-help",
  "conversation-copy-help",
  "brain-refresh-help",
  "ai-model-help",
  "ai-key-help",
  "settings-gmail-error-help",
  "settings-google-calendar-preservation",
  "mail-secure-storage-help",
  "compose-signature-switch-help",
  "blocked-senders-note",
  "mbox-format-help",
  "mbox-duplicate-help",
  "mbox-limits",
  "compose-preview-recipient-domains-help",
  "compose-preview-bcc-roster-help",
  "ipc-diagnostics-note",
  "gmail-error-diagnostics-note",
  "performance-diagnostics-note",
  "mail-body-cache-note",
];
for (const id of removedProseIds) {
  assert.ok(!html.includes(`id="${id}"`), `removed prose wall id="${id}" reappeared in renderer/index.html`);
}

// Engineering jargon snippets that must not reappear in visible index.html panels.
const forbiddenManualCopy = [
  "8 ms budget after each message",
  "reuses up to 32 saved boundaries",
  "1,024,000 UTF-8 bytes locally",
  "RFC 6851 MOVE",
  "Ctime-style From separators required",
  "Pending messages send while Morrow is open; a missed time sends on the next launch.",
];
for (const snippet of forbiddenManualCopy) {
  assert.ok(!html.includes(snippet), `engineering-manual copy reappeared: ${snippet}`);
}

// 2. All test- and JS-coupled help/status IDs and contract substrings stay intact.
const requiredContracts = [
  ["list-coverage", null],
  ["calendar-save-note", /Cancel closes this editor, not a pending save or delete/],
  ["mail-oauth-renewal-help", /Temporary network, sign-in-service or secure-storage errors/],
  ["compose-editing-help", null],
  ["signature-identity-help", /Typing before signatures finish loading is kept/],
  ["pref-images-help", /tracking|report when/i],
  ["about-summary", null],
  ["account-recovery", null],
  ["inbox-rules-note", null],
  ["connect-google-help", /no password is needed in Morrow/],
  ["setup-images-help", null],
  ["local-folders-help", /All Account Mail or Local Folders/],
  ["brain-persona-hint", /Refresh distills the living profile\./],
  ["pref-accent-help", /Theme sets the light or dark shell/],
  ["mail-notifications-help", /running.*syncing.*Do Not Disturb/],
  ["google-oauth-default-help", /bundled Desktop client by default when present/],
  ["settings-gmail-migration", null],
  ["brain-compose-basic", /Most people only need a display name\./],
  ["brain-compose-how", /How this works/],
  ["mbox-help", null],
  ["timeline-description", null],
  ["bot-account-help", /cached mail headers from Sent and Drafts/],
  ["bot-untrusted-note", /Message text is untrusted/],
  ["compose-preview-links", /highlight its location in the message without opening it/],
  ["compose-preview", /Remote images stay blocked/],
  ["brain-skills", /Skills run on demand/],
  ["brain-rules", /Each row is one rule\./],
];
for (const [id, pattern] of requiredContracts) {
  const re = new RegExp(`<([a-z0-9-]+)\\b[^>]*id="${id}"[^>]*>([\\s\\S]*?)</\\1>`);
  const match = html.match(re);
  assert.ok(match || html.includes(`id="${id}"`), `required test-coupled element id="${id}" missing`);
  if (pattern) {
    assert.ok(match, `could not inspect text of id="${id}"`);
    assert.match(match[2], pattern, `contract text missing on id="${id}"`);
  }
}

// 3. Zero dangling aria-describedby targets in renderer/index.html.
const allIds = new Set([...html.matchAll(/\bid="([^"]+)"/g)].map((m) => m[1]));
for (const m of html.matchAll(/\baria-describedby="([^"]+)"/g)) {
  for (const ref of m[1].trim().split(/\s+/)) {
    assert.ok(allIds.has(ref), `dangling aria-describedby target "${ref}" in renderer/index.html`);
  }
}

// 4. The 3 upgraded SVGs use .ico + .ico-p, viewBox="0 0 24 24", currentColor, aria-hidden="true".
const brainSummary = html.match(/<details id="brain-identity">[\s\S]*?<summary>([\s\S]*?)<\/summary>/);
assert.ok(brainSummary, "#brain-identity summary missing");
assert.match(brainSummary[1], /<svg[^>]*class="[^"]*\bico\b[^"]*\bico-chev-d\b[^"]*"[^>]*viewBox="0 0 24 24"[^>]*stroke="currentColor"[^>]*aria-hidden="true"/);
assert.match(brainSummary[1], /class="[^"]*\bico-p\b/);

for (const pickerId of ["move-picker", "label-picker"]) {
  const dialog = html.match(new RegExp(`<dialog id="${pickerId}"[\\s\\S]*?</dialog>`));
  assert.ok(dialog, `#${pickerId} dialog missing`);
  assert.match(dialog[0], /<svg[^>]*class="[^"]*\bico\b[^"]*\bico-search\b[^"]*"[^>]*viewBox="0 0 24 24"[^>]*stroke="currentColor"[^>]*aria-hidden="true"/);
  assert.match(dialog[0], /class="[^"]*\bico-p\b[^"]*\bico-lens\b/);
}

// 5. Security & CSS hygiene: zero inline style= in index.html, dead CSS selector cleaned.
assert.ok(!/\sstyle="/.test(html), "inline style= attribute found in renderer/index.html");
assert.ok(!css.includes("#agent-learned-help"), "dead #agent-learned-help selector remains in renderer/app.css");
assert.ok(css.includes("#brain-identity[open] > summary svg.ico-chev-d .ico-head"), "open chevron rule missing in renderer/app.css");

console.log(
  `check-ux-clean-copy ok: ${removedProseIds.length} prose-wall IDs removed, ${requiredContracts.length} coupled IDs preserved, 0 dangling aria-describedby, 3 SVGs upgraded to .ico/.ico-p`
);
