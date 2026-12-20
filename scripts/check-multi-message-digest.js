"use strict";

const assert = require("node:assert/strict");
const { execFile, execFileSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const http = require("node:http");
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

function seedMailDb(dbPath) {
  const sql = `
CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, provider TEXT);
INSERT INTO accounts VALUES ('acc-1', 'leo@fixture.invalid', 'imap'), ('acc-2', 'work@fixture.invalid', 'imap');
CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known_name TEXT, unread_count INTEGER DEFAULT 0);
INSERT INTO folders VALUES ('acc-1', 'INBOX', 'Inbox', 'inbox', 2), ('acc-2', 'INBOX', 'Inbox', 'inbox', 2);
CREATE TABLE messages (
  id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
  uid INTEGER DEFAULT 0, uid_validity INTEGER DEFAULT 0, thread_id TEXT,
  rfc_message_id TEXT, in_reply_to TEXT, subject TEXT, from_addr TEXT,
  from_address TEXT, from_display_name TEXT, to_json TEXT, cc_json TEXT, bcc_json TEXT,
  date_iso TEXT, unread INTEGER DEFAULT 0, starred INTEGER DEFAULT 0, snippet TEXT,
  text_body TEXT, html_body TEXT, attachments_json TEXT, has_attachments INTEGER DEFAULT 0,
  has_body INTEGER DEFAULT 1, body_complete INTEGER DEFAULT 1, body_warning TEXT,
  is_draft INTEGER DEFAULT 0, draft_pending INTEGER DEFAULT 0, list_sort_ts INTEGER DEFAULT 1000,
  disposition_json TEXT
);
INSERT INTO messages (id, account_id, folder_path, thread_id, subject, from_addr, from_address, date_iso, text_body, has_body, body_complete, list_sort_ts) VALUES
  ('m1', 'acc-1', 'INBOX', 't1', 'Quote A', 'Alice <alice@fixture.invalid>', 'alice@fixture.invalid', '2026-12-01T10:00:00Z', 'Contractor A quotes USD 1,200 valid until Dec 28.', 1, 1, 4000),
  ('m2', 'acc-1', 'INBOX', 't2', 'Quote B', 'Bob <bob@fixture.invalid>', 'bob@fixture.invalid', '2026-12-01T11:00:00Z', 'Contractor B quotes USD 980 deposit required.', 1, 1, 3000),
  ('m3', 'acc-2', 'INBOX', 't3', 'Delivery update', 'Carrier <ship@fixture.invalid>', 'ship@fixture.invalid', '2026-12-01T12:00:00Z', 'Parcel arrives Friday 14:00.', 1, 1, 2000),
  ('m4', 'acc-2', 'INBOX', 't4', 'School notice', 'School <info@fixture.invalid>', 'info@fixture.invalid', '2026-12-01T13:00:00Z', 'Return signed slip by Wednesday.', 1, 1, 1000);
`;
  execFileSync("sqlite3", [dbPath, sql], { stdio: "pipe" });
}

async function nativeScenario() {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const waitFor = async (fn, label, ms = 10000) => {
    const end = Date.now() + ms;
    while (Date.now() < end) {
      if (fn()) return;
      await sleep(25);
    }
    throw new Error("Timed out waiting for: " + label);
  };
  await waitFor(() => typeof window.morrowSelectionDigest === "object" && typeof openSelectionMenu === "function", "digest loaded");
  const rows = [
    { id: "m1", accountId: "acc-1", folderId: "INBOX", bodyEpoch: 0, bodyComplete: true, subject: "Quote A", from: "Alice <alice@fixture.invalid>", date: "2026-12-01T10:00:00Z", snippet: "USD 1,200" },
    { id: "m2", accountId: "acc-1", folderId: "INBOX", bodyEpoch: 0, bodyComplete: true, subject: "Quote B", from: "Bob <bob@fixture.invalid>", date: "2026-12-01T11:00:00Z", snippet: "USD 980" },
    { id: "m3", accountId: "acc-2", folderId: "INBOX", bodyEpoch: 0, bodyComplete: true, subject: "Delivery update", from: "Carrier <ship@fixture.invalid>", date: "2026-12-01T12:00:00Z", snippet: "Friday 14:00" },
    { id: "m4", accountId: "acc-2", folderId: "INBOX", bodyEpoch: 0, bodyComplete: true, subject: "School notice", from: "School <info@fixture.invalid>", date: "2026-12-01T13:00:00Z", snippet: "Wednesday" },
  ];
  state.accounts = [
    { id: "acc-1", email: "leo@fixture.invalid", name: "Personal", platform: "imap", bodyEpoch: 0, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", unreadCount: 2 }], more: [] } },
    { id: "acc-2", email: "work@fixture.invalid", name: "Work", platform: "imap", bodyEpoch: 0, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", unreadCount: 2 }], more: [] } },
  ];
  state.accountId = "acc-1"; state.folderId = "INBOX"; state.view = "mail"; state.emails = rows; state.selectedIds = rows.map((r) => r.id);
  const sixteen = Array.from({ length: 16 }, (_, i) => ({ id: "x" + i, accountId: "acc-1", folderId: "INBOX", bodyEpoch: 0 }));
  if (!window.morrowSelectionDigest.disabledReason(sixteen, { ids: sixteen.map((r) => r.id) })) throw new Error("16-row selection must be disabled");
  const unhandledRejections = [];
  window.addEventListener("unhandledrejection", (event) => {
    unhandledRejections.push(event.reason instanceof Error ? event.reason.message : String(event.reason));
  });
  const card = () => document.getElementById("selection-digest");
  const reader = () => document.getElementById("reader");

  // 1. Real WKWebView -> Rust IPC fail-closed check (--smoke sets live_draft_worker_enabled=false).
  openSelectionMenu(100, 100, null);
  const menuItem = [...document.querySelectorAll('#organize-menu [role="menuitem"]')].find((el) => el.textContent.trim() === "Summarize selected");
  if (!menuItem || menuItem.disabled) throw new Error("Summarize selected menu item missing or disabled");
  menuItem.click();
  await waitFor(() => card() && !card().hidden && [...card().querySelectorAll("button")].some((b) => b.textContent.trim() === "Review AI settings"), "real IPC fail-closed Review AI settings");
  const failStatus = card().querySelector('[data-role="digest-status"]').textContent;
  if (!/AI connection/i.test(failStatus)) throw new Error("Unexpected fail-closed status: " + failStatus);
  if (card().parentElement !== document.getElementById("reader-area")) throw new Error("Card must mount inside #reader-area");

  // 2. Real WKWebView pure-DOM digest rendering + real openMessage cross-account clicks + missing-source catch.
  const digestReply = {
    reqId: "wk-ok-1",
    digest: {
      mainPoint: "Two contractor quotes, one delivery, and one school notice.",
      bullets: [
        { text: "Alice quotes USD 1,200 valid until Dec 28.", sources: [1] },
        { text: "Bob quotes USD 980 with deposit required.", sources: [2] },
        { text: "Carrier arrives Friday 14:00; school slip due Wednesday.", sources: [3, 4] },
      ],
    },
    sources: rows.map((r, i) => ({ index: i + 1, accountId: r.accountId, emailId: r.id, subject: r.subject, from: r.from, date: r.date, truncated: false })),
    coverage: { messages: 4, truncated: 0, requestBytes: 1200, calls: 1 },
  };
  await window.morrowSelectionDigest.start(rows, {
    selection: { ids: rows.map((r) => r.id) },
    newReqId: () => "wk-ok-1",
    bodyIdentity,
    layout: "right",
    getLayout: () => state.prefs.mailView?.layout || "right",
    onOpenSource: openDigestSourceMessage,
    onOpenAiSettings: openAiSetup,
    call: async (ch, p) => {
      if (ch === "mail:summarizeEmail" && p.mode === "multi" && p.reqId === "wk-ok-1") return digestReply;
      throw new Error("unexpected call " + ch);
    },
  });
  const chips = [...card().querySelectorAll(".selection-digest-link")];
  if (chips.length !== 4) throw new Error("expected 4 chips, got " + chips.length + " status=" + card().querySelector('[data-role="digest-status"]').textContent + " body=" + card().querySelector('[data-role="digest-body"]').textContent);
  chips[0].click();
  await waitFor(() => reader() && /Quote A/.test(reader().textContent || "") && /USD 1,200/.test(reader().textContent || ""), "real openMessage rendered m1 in #reader");
  if (card().hidden) throw new Error("digest hid after first source click");
  chips[2].click();
  await waitFor(() => reader() && /Delivery update/.test(reader().textContent || "") && /Friday 14:00/.test(reader().textContent || ""), "real openMessage rendered cross-account m3 in #reader");
  if (card().hidden) throw new Error("digest hid after cross-account m3 source click");
  const opened = [
    { id: "m1", accountId: "acc-1" },
    { id: "m3", accountId: "acc-2" },
  ];

  // Missing source email: must surface cleanly via showStatus and produce zero unhandled rejections.
  showStatus("", false);
  const missingRows = [
    { id: "missing-999", accountId: "acc-1", folderId: "INBOX", bodyEpoch: 0, bodyComplete: true, subject: "Missing", from: "Ghost <ghost@fixture.invalid>", date: "2026-12-01T14:00:00Z", snippet: "" },
    rows[0],
  ];
  await window.morrowSelectionDigest.start(missingRows, {
    selection: { ids: missingRows.map((r) => r.id) },
    newReqId: () => "wk-missing-1",
    bodyIdentity,
    layout: "right",
    getLayout: () => "right",
    onOpenSource: openDigestSourceMessage,
    onOpenAiSettings: openAiSetup,
    call: async (ch, p) => {
      if (ch === "mail:summarizeEmail" && p.mode === "multi" && p.reqId === "wk-missing-1") {
        return {
          reqId: "wk-missing-1",
          digest: { mainPoint: "Missing source test.", bullets: [{ text: "Missing item.", sources: [1] }] },
          sources: missingRows.map((r, i) => ({ index: i + 1, accountId: r.accountId, emailId: r.id, subject: r.subject, from: r.from, date: r.date, truncated: false })),
          coverage: { messages: 2, truncated: 0, requestBytes: 200, calls: 1 },
        };
      }
      throw new Error("unexpected call " + ch);
    },
  });
  const missingChip = card().querySelector(".selection-digest-link");
  if (!missingChip) throw new Error("missing source chip not rendered");
  missingChip.click();
  await waitFor(() => {
    const el = document.getElementById("status");
    return el && el.classList.contains("error") && (el.textContent || "").trim().length > 0;
  }, "missing source error surfaced via showStatus");
  const missingStatus = document.getElementById("status").textContent.trim();
  await sleep(50);
  if (unhandledRejections.length) throw new Error("unexpected unhandledRejection: " + unhandledRejections.join("; "));
  if (card().hidden) throw new Error("digest hid after missing source click");

  // 3. Separate window layout + Cancel.
  state.prefs.mailView = { layout: "window", listHeight: 320 };
  window.morrowSelectionDigest.place("window");
  const movedToMessages = card().parentElement === document.getElementById("messages");
  if (!movedToMessages || effectiveMailViewLayout() !== "window") throw new Error("Separate window layout failed");

  const cancelledReqs = [];
  window.morrowSelectionDigest.start(rows, {
    selection: { ids: rows.map((r) => r.id) },
    newReqId: () => "wk-cancel-1",
    bodyIdentity,
    layout: "right",
    getLayout: () => "right",
    onOpenSource: openDigestSourceMessage,
    onOpenAiSettings: openAiSetup,
    call: (ch, p) => ch === "mail:cancelSummary"
      ? (cancelledReqs.push(p.reqId), Promise.resolve(true))
      : new Promise(() => {}),
  });
  await waitFor(() => card().querySelector('[data-action="digest-cancel"]').hidden === false, "cancel visible");
  card().querySelector('[data-action="digest-cancel"]').click();
  await waitFor(() => /cancelled/i.test(card().querySelector('[data-role="digest-status"]').textContent), "cancel status");
  if (cancelledReqs[0] !== "wk-cancel-1") throw new Error("cancel reqId mismatch");

  // 4. acceptBodyAccounts -> pruneRemovedAccounts keeps __morrow_local__ and clears removed connected accounts.
  const localRows = [
    { id: "loc-1", accountId: "__morrow_local__", folderId: "Local", bodyEpoch: 0, bodyComplete: true, subject: "Local 1", from: "Local <local@fixture.invalid>", date: "2026-12-01T10:00:00Z", snippet: "" },
    { id: "loc-2", accountId: "__morrow_local__", folderId: "Local", bodyEpoch: 0, bodyComplete: true, subject: "Local 2", from: "Local <local@fixture.invalid>", date: "2026-12-01T11:00:00Z", snippet: "" },
  ];
  await window.morrowSelectionDigest.start(localRows, {
    selection: { ids: localRows.map((r) => r.id) },
    newReqId: () => "wk-local-1",
    bodyIdentity,
    layout: "right",
    getLayout: () => "right",
    onOpenSource: openDigestSourceMessage,
    onOpenAiSettings: openAiSetup,
    call: async (ch, p) => ({
      reqId: p.reqId,
      digest: { mainPoint: "Local digest.", bullets: [{ text: "Local note.", sources: [1, 2] }] },
      sources: localRows.map((r, i) => ({ index: i + 1, accountId: r.accountId, emailId: r.id, subject: r.subject, from: r.from, date: r.date, truncated: false })),
      coverage: { messages: 2, truncated: 0, requestBytes: 100, calls: 1 },
    }),
  });
  acceptBodyAccounts([
    { id: "acc-1", email: "leo@fixture.invalid", name: "Personal", platform: "imap", bodyEpoch: 0, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", unreadCount: 2 }], more: [] } },
  ]);
  const localDigestKept = Boolean(card() && !card().hidden);
  if (!localDigestKept) throw new Error("acceptBodyAccounts pruned __morrow_local__ digest");

  await window.morrowSelectionDigest.start(rows, {
    selection: { ids: rows.map((r) => r.id) },
    newReqId: () => "wk-prune-1",
    bodyIdentity,
    layout: "right",
    getLayout: () => "right",
    onOpenSource: openDigestSourceMessage,
    onOpenAiSettings: openAiSetup,
    call: async (ch, p) => ({
      reqId: p.reqId,
      digest: { mainPoint: "Connected digest.", bullets: [{ text: "Cross account.", sources: [1, 3] }] },
      sources: rows.map((r, i) => ({ index: i + 1, accountId: r.accountId, emailId: r.id, subject: r.subject, from: r.from, date: r.date, truncated: false })),
      coverage: { messages: 4, truncated: 0, requestBytes: 100, calls: 1 },
    }),
  });
  acceptBodyAccounts([
    { id: "acc-1", email: "leo@fixture.invalid", name: "Personal", platform: "imap", bodyEpoch: 0, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", unreadCount: 2 }], more: [] } },
  ]);
  const removedAccountCleared = !card() || card().hidden;
  if (!removedAccountCleared) throw new Error("acceptBodyAccounts failed to clear removed connected account digest");
  if (unhandledRejections.length) throw new Error("unexpected unhandledRejection: " + unhandledRejections.join("; "));
  window.morrowSelectionDigest.dismiss();
  return { ok: true, failStatus, chips: chips.length, opened, missingStatus, unhandledRejections: unhandledRejections.length, movedToMessages, cancelledReqs, localDigestKept, removedAccountCleared };
}

async function main() {
  if (!fs.existsSync(binary) || process.env.MORROW_REBUILD_MACOS === "1") {
    execFileSync("cargo", ["build", "--locked", "--manifest-path", path.join(crate, "Cargo.toml")], { cwd: root, env: envBase, stdio: "inherit" });
  }
  let hits = 0;
  const server = http.createServer((req, res) => { req.on("data", () => {}); req.on("end", () => { hits += 1; res.writeHead(500).end(); }); });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const stage = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-digest-stage-"));
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-dev-profile-digest-"));
  const storeUuid = storeUuidFor(profile);
  try {
    for (const name of ["renderer", "shared", "resources", "rust/desktop-macos/src", "rust/desktop-fixture"]) {
      fs.cpSync(path.join(root, name), path.join(stage, name), { recursive: true });
    }
    fs.copyFileSync(path.join(root, "package.json"), path.join(stage, "package.json"));
    generateFeatureCatalog(path.join(stage, "renderer/features"), path.join(stage, "renderer/features-catalog.js"));
    const dbPath = path.join(profile, "mail.sqlite");
    seedMailDb(dbPath);
    const dbBefore = fs.readFileSync(dbPath);
    fs.writeFileSync(path.join(profile, "ai.json"), JSON.stringify({ authMode: "api_key", baseUrl: `http://127.0.0.1:${server.address().port}/v1`, model: "smoke", apiKey: "sk-smoke" }), { mode: 0o600 });
    fs.writeFileSync(path.join(stage, "rust/desktop-macos/src/live-smoke.js"), `return (${nativeScenario})();\n`);
    const { stdout } = await promisify(execFile)(binary, [stage, "--live-profile", profile, "--smoke"], {
      cwd: root, env: { ...process.env, MORROW_MAIL_SECRETS: "memory", MORROW_AI_CONFIG_DIR: profile }, timeout: 60_000,
    });
    assert.equal(hits, 0, `--smoke must make 0 outbound HTTP hits, got ${hits}`);
    assert.deepEqual(fs.readFileSync(dbPath), dbBefore, "mail.sqlite must remain unchanged");
    console.log(JSON.stringify({ ok: true, hits, dbUnchanged: true, stdout: stdout.trim() }));
  } finally {
    server.close();
    fs.rmSync(stage, { recursive: true, force: true });
    fs.rmSync(profile, { recursive: true, force: true });
    for (const u of [storeUuid.toUpperCase(), storeUuid.toLowerCase()]) { const d = path.join(os.homedir(), "Library", "WebKit", "morrow-webview", "WebsiteDataStore", u); if (fs.existsSync(d)) fs.rmSync(d, { recursive: true, force: true }); }
  }
}
main().catch((err) => { console.error(err); process.exit(1); });
