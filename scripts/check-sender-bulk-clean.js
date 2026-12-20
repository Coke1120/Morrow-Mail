"use strict";

const assert = require("node:assert/strict");
const { execFile, execFileSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { promisify } = require("node:util");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

assert.equal(process.platform, "darwin", "Run on macOS");

const root = path.resolve(__dirname, "..");
const crate = "rust/desktop-macos";
const target = resolveTargetDir(root, crate);
const binary = path.join(target, "debug", "morrow-desktop-macos");
const envBase = { ...process.env, CARGO_TARGET_DIR: target, CARGO_INCREMENTAL: "0" };

function storeUuidFor(profileDir) {
  const real = fs.realpathSync.native(profileDir);
  const digest = createHash("sha256").update("morrow-mail-wkwebsitedatastore-v1:").update(real).digest();
  digest[6] = (digest[6] & 0x0f) | 0x50;
  digest[8] = (digest[8] & 0x3f) | 0x80;
  const h = digest.subarray(0, 16).toString("hex");
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20, 32)}`;
}

function seedFixture(profile) {
  const dbPath = path.join(profile, "mail.sqlite");
  const sql = `
CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL DEFAULT '', profile TEXT NOT NULL DEFAULT 'custom',
  imap_host TEXT NOT NULL DEFAULT 'imap.fixture.invalid', imap_port INTEGER NOT NULL DEFAULT 993, imap_tls INTEGER NOT NULL DEFAULT 1,
  smtp_host TEXT NOT NULL DEFAULT 'smtp.fixture.invalid', smtp_port INTEGER NOT NULL DEFAULT 465, smtp_tls INTEGER NOT NULL DEFAULT 1,
  delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL DEFAULT 1,
  display_name TEXT, label TEXT, send_as_json TEXT, auth_kind TEXT NOT NULL DEFAULT 'password',
  mail_transport TEXT NOT NULL DEFAULT 'imap', gmail_generation INTEGER);
INSERT INTO accounts (id, email, username) VALUES ('acc-1', 'leo@fixture.invalid', 'leo@fixture.invalid');
CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, provider_id TEXT,
  unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
  uid_cursor INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, initial_sync_done INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY (account_id, path));
INSERT INTO folders (account_id, path, name, well_known, unread, total) VALUES
  ('acc-1', 'INBOX', 'Inbox', 'inbox', 2, 7),
  ('acc-1', 'Archive', 'Archive', 'archive', 0, 1);
CREATE TABLE messages (
  id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
  uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '',
  rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
  from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
  date_iso TEXT NOT NULL, date_source TEXT, unread INTEGER DEFAULT 0, starred INTEGER DEFAULT 0, snippet TEXT NOT NULL DEFAULT '',
  text_body TEXT, html_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', has_attachments INTEGER DEFAULT 0,
  has_body INTEGER DEFAULT 1, body_complete INTEGER DEFAULT 1, body_warning TEXT,
  is_draft INTEGER DEFAULT 0, draft_pending INTEGER DEFAULT 0, list_sort_ts INTEGER DEFAULT 1000,
  disposition_json TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, gmail_id TEXT
);
CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject_folded TEXT DEFAULT '', sender_folded TEXT DEFAULT '', body_folded TEXT DEFAULT '');
INSERT INTO messages (id, account_id, folder_path, uid, thread_id, subject, from_addr, from_address, date_iso, unread, snippet, text_body, list_sort_ts) VALUES
  ('m-alert-1', 'acc-1', 'INBOX', 1, 't-alerts', 'Alert 1', 'Service Alerts <Alerts@Service.Example>', 'alerts@service.example', '2026-12-01T10:00:00Z', 0, 'Oldest', 'Oldest alert', 1000),
  ('m-alert-2', 'acc-1', 'INBOX', 2, 't-alerts', 'Alert 2', 'alerts@service.example', 'alerts@service.example', '2026-12-02T10:00:00Z', 1, 'Unread older', 'Unread alert', 2000),
  ('m-alert-3', 'acc-1', 'INBOX', 3, 't-alerts', 'Alert 3', 'Service <alerts@service.example>', 'alerts@service.example', '2026-12-03T10:00:00Z', 0, 'Read mid', 'Read mid alert', 3000),
  ('m-alert-4', 'acc-1', 'INBOX', 4, 't-alerts', 'Alert 4', 'Service <alerts@service.example>', 'alerts@service.example', '2026-12-04T10:00:00Z', 0, 'Read newer', 'Read newer alert', 4000),
  ('m-alert-5', 'acc-1', 'INBOX', 5, 't-alerts', 'Alert 5', 'Service <alerts@service.example>', 'alerts@service.example', '2026-12-05T10:00:00Z', 1, 'Newest', 'Newest alert', 5000),
  ('m-bob', 'acc-1', 'INBOX', 6, 't-bob', 'Fwd: alerts@service.example', 'Bob <bob@other.example>', 'bob@other.example', '2026-12-06T10:00:00Z', 0, 'Mentions alerts@service.example', 'Body mentions alerts@service.example', 6000),
  ('m-vip', 'acc-1', 'INBOX', 7, 't-vip', 'VIP notice', 'VIP <vip.alerts@service.example>', 'vip.alerts@service.example', '2026-12-07T10:00:00Z', 0, 'Superstring', 'Different sender', 7000),
  ('m-arch', 'acc-1', 'Archive', 8, 't-arch', 'Archived alert', 'Service <alerts@service.example>', 'alerts@service.example', '2026-11-01T10:00:00Z', 0, 'Archived', 'Archived alert', 500);
INSERT INTO message_fts_doc (message_id) SELECT id FROM messages;
INSERT OR IGNORE INTO message_fts VALUES
  ('service','m-alert-1','sender'),('alerts','m-alert-1','sender'),('example','m-alert-1','sender'),
  ('alerts','m-alert-2','sender'),('service','m-alert-2','sender'),('example','m-alert-2','sender'),
  ('service','m-alert-3','sender'),('alerts','m-alert-3','sender'),('example','m-alert-3','sender'),
  ('service','m-alert-4','sender'),('alerts','m-alert-4','sender'),('example','m-alert-4','sender'),
  ('service','m-alert-5','sender'),('alerts','m-alert-5','sender'),('example','m-alert-5','sender'),
  ('bob','m-bob','sender'),('other','m-bob','sender'),('example','m-bob','sender'),
  ('alerts','m-bob','subject'),('service','m-bob','subject'),('example','m-bob','subject'),
  ('vip','m-vip','sender'),('alerts','m-vip','sender'),('service','m-vip','sender'),('example','m-vip','sender'),
  ('service','m-arch','sender'),('alerts','m-arch','sender'),('example','m-arch','sender');
`;
  execFileSync("sqlite3", [dbPath, sql], { stdio: "pipe" });
  return dbPath;
}

async function nativeScenario() {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const waitFor = async (pred, label, timeout = 15000) => {
    const start = Date.now();
    while (Date.now() - start < timeout) {
      try { if (pred()) return; } catch {}
      await sleep(50);
    }
    throw new Error("Timed out waiting for: " + label);
  };
  await waitFor(() => typeof loadList === "function" && typeof selectFolder === "function" && document.getElementById("sender-filter-bar"), "app booted");
  if (!state.accounts.some((a) => a.id === "acc-1")) {
    state.accounts = [{
      id: "acc-1", email: "leo@fixture.invalid", platform: "imap", bodyEpoch: 1,
      imapUsername: "leo@fixture.invalid", authKind: "password", mailTransport: "imap",
      imapSmtpCustom: { imap: { host: "imap.fixture.invalid", port: 993, tls: true }, smtp: { host: "smtp.fixture.invalid", port: 465, tls: true } },
      folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", unreadCount: 2 }, { id: "Archive", name: "Archive", wellKnownName: "archive" }], more: [] },
    }];
  }
  state.view = "mail"; state.allInbox = false; state.outbox = false;
  state.accountId = "acc-1"; state.folderId = "INBOX";
  await loadList(false, 0, { cacheOnly: true });
  await waitFor(() => document.querySelector("[data-email-id='m-alert-3'] button"), "mailbox rows loaded");
  const initialCount = state.emails.length;
  if (initialCount !== 7) throw new Error("Expected 7 Inbox rows, got " + initialCount);

  // 1. Right-click -> More from this sender.
  const targetBtn = document.querySelector("[data-email-id='m-alert-3'] button");
  targetBtn.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2, clientX: 25, clientY: 25 }));
  await waitFor(() => !document.getElementById("organize-menu").hidden, "organize menu open");
  const menuItem = [...document.querySelectorAll('#organize-menu [role="menuitem"]')].find((b) => b.textContent === "More from this sender");
  if (!menuItem || menuItem.disabled) throw new Error("Missing or disabled More from this sender menu item");
  menuItem.click();

  await waitFor(() => !document.getElementById("sender-filter-bar").hidden && state.emails.length === 5, "sender filter applied");
  const labelText = document.getElementById("sender-filter-label").textContent;
  if (labelText !== "From: alerts@service.example (5)") throw new Error("Unexpected sender label: " + labelText);
  const shownIds = state.emails.map((e) => e.id).sort();
  const expectedIds = ["m-alert-1", "m-alert-2", "m-alert-3", "m-alert-4", "m-alert-5"];
  if (JSON.stringify(shownIds) !== JSON.stringify(expectedIds)) throw new Error("Wrong filtered IDs: " + shownIds.join(","));

  // 2. Keep unread selects read rows only, and disables thread expansion on reviewedRemoval.
  state.prefs.conversation = true;
  document.getElementById("sender-keep-unread").click();
  await waitFor(() => state.selectedIds.length === 3, "keep unread selected 3 read rows");
  const unreadSel = state.selectedIds.slice().sort();
  if (JSON.stringify(unreadSel) !== JSON.stringify(["m-alert-1", "m-alert-3", "m-alert-4"])) throw new Error("Keep unread wrong IDs: " + unreadSel.join(","));
  const archReview = await reviewedRemoval(selectedMessages().map(withSelectionMembers), "archive");
  if (archReview.calls.some((c) => /thread/i.test(c.channel))) throw new Error("Archive expanded thread!");
  if (archReview.rows.some((r) => r.id === "m-alert-2" || r.id === "m-alert-5")) throw new Error("Archive included kept unread row!");

  // 3. Keep latest 1 keeps m-alert-5 unselected under BOTH Date DESC and Date ASC.
  for (const dir of ["desc", "asc"]) {
    state.listSort = { sortBy: "date", sortDirection: dir };
    await loadList(false, 0, { cacheOnly: true });
    await waitFor(() => state.emails.length === 5, "reloaded " + dir);
    document.getElementById("sender-keep-latest").click();
    await waitFor(() => state.selectedIds.length === 4, "keep latest selected 4 rows in " + dir);
    if (state.selectedIds.includes("m-alert-5")) throw new Error("Keep latest selected newest row in " + dir);
    const trashReview = await reviewedRemoval(selectedMessages().map(withSelectionMembers), "trash");
    if (trashReview.calls.some((c) => /thread/i.test(c.channel))) throw new Error("Trash expanded thread in " + dir);
    if (trashReview.rows.some((r) => r.id === "m-alert-5")) throw new Error("Trash included kept latest row in " + dir);
  }

  // 4. Verify axe-core if bundled (light + dark).
  const axeViolations = {};
  if (typeof window.axe?.run === "function") {
    for (const theme of ["light", "dark"]) {
      document.documentElement.dataset.theme = theme;
      const audit = await window.axe.run(document.getElementById("sender-filter-bar"), {
        runOnly: { type: "tag", values: ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] },
      });
      axeViolations[theme] = audit.violations.map((v) => v.id);
      if (axeViolations[theme].length) throw new Error(`axe ${theme} violations: ` + axeViolations[theme].join(", "));
    }
  }

  // 5. Clear returns to full 7-row Inbox.
  document.getElementById("sender-filter-clear").click();
  await waitFor(() => document.getElementById("sender-filter-bar").hidden && state.emails.length === 7, "filter cleared");
  return { ok: true, initialCount, filteredCount: shownIds.length, unreadKeepVerified: true, latestKeepDescAscVerified: true, threadExpandDisabled: true, axeViolations };
}

async function main() {
  if (!fs.existsSync(binary) || process.env.MORROW_REBUILD_MACOS === "1") {
    execFileSync("cargo", ["build", "--locked", "--manifest-path", path.join(crate, "Cargo.toml")], { cwd: root, env: envBase, stdio: "inherit" });
  }
  const stage = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-sender-stage-"));
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-dev-profile-sender-"));
  const storeUuid = storeUuidFor(profile);
  try {
    for (const name of ["renderer", "shared", "resources", "rust/desktop-macos/src", "rust/desktop-fixture"]) {
      fs.cpSync(path.join(root, name), path.join(stage, name), { recursive: true });
    }
    fs.copyFileSync(path.join(root, "package.json"), path.join(stage, "package.json"));
    generateFeatureCatalog(path.join(stage, "renderer/features"), path.join(stage, "renderer/features-catalog.js"));
    seedFixture(profile);
    fs.writeFileSync(path.join(stage, "rust/desktop-macos/src/live-smoke.js"), `return (${nativeScenario})();\n`);
    const { stdout } = await promisify(execFile)(binary, [stage, "--live-profile", profile, "--smoke"], {
      cwd: root, env: { ...process.env, MORROW_MAIL_SECRETS: "memory" }, timeout: 60_000,
    });
    console.log(stdout.trim());
  } finally {
    fs.rmSync(stage, { recursive: true, force: true });
    fs.rmSync(profile, { recursive: true, force: true });
    for (const u of [storeUuid.toUpperCase(), storeUuid.toLowerCase()]) {
      const d = path.join(os.homedir(), "Library", "WebKit", "morrow-webview", "WebsiteDataStore", u);
      if (fs.existsSync(d)) fs.rmSync(d, { recursive: true, force: true });
    }
  }
}
main().catch((err) => { console.error(err); process.exit(1); });
