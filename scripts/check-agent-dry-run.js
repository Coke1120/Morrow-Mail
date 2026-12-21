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

function sha256(file) {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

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
CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, provider TEXT);
INSERT INTO accounts VALUES ('acc-1', 'leo@fixture.invalid', 'imap');
CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known_name TEXT, unread_count INTEGER DEFAULT 0);
INSERT INTO folders VALUES ('acc-1', 'INBOX', 'Inbox', 'inbox', 2);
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
INSERT INTO messages (id, account_id, folder_path, thread_id, subject, from_addr, from_address, date_iso, snippet, text_body, has_body, body_complete, list_sort_ts) VALUES
  ('m-bill', 'acc-1', 'INBOX', 't1', 'Utility bill <img src=x onerror=window.__xss=1>', 'Billing <billing@utility.example>', 'billing@utility.example', '2026-12-19T09:15:00Z', 'Due Friday', 'Amount due Friday.', 1, 1, 2000),
  ('m-news', 'acc-1', 'INBOX', 't2', 'Weekend sale picks', 'Shop <news@shop.example>', 'news@shop.example', '2026-12-19T08:00:00Z', 'Deals inside', 'Newsletter deals.', 1, 1, 1000);
`;
  execFileSync("sqlite3", [dbPath, sql], { stdio: "pipe" });
  const agentPath = path.join(profile, "agent.json");
  fs.writeFileSync(
    agentPath,
    JSON.stringify({
      version: 1,
      removed: [],
      proposals: [{ id: "prop-existing", messageId: "m-bill", labelName: "Keep", status: "pending", createdAt: "2026-12-18T10:00:00.000Z" }],
      runs: [{ id: "run-existing", kind: "skill", skillId: "morning-brief", name: "Morning Brief", status: "completed", triggerSource: "manual", at: "2026-12-18T10:00:00.000Z" }],
      precheckRuns: [],
      schedules: [{ skillId: "organize-inbox", kind: "interval", everyMinutes: 60, paused: true, revision: 1 }],
    }, null, 2),
    { mode: 0o600 },
  );
  return { dbPath, agentPath };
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
  await waitFor(() => document.getElementById("agent-panel") && typeof dryRunBrainSkill === "function", "app booted");
  // Open Agent -> Skills directly so automatic Home triage does not mutate agent.json before dry-run.
  state.view = "agent";
  document.getElementById("agent-panel").hidden = false;
  showAgentTab("tools");
  await Promise.all([loadStudio(), loadBrainSkills()]);
  await waitFor(() => document.querySelector("[data-skill-action='dry-run']"), "dry-run button rendered");

  const skillId = "organize-inbox";
  const btn = [...document.querySelectorAll("[data-skill-action='dry-run']")].find((b) => b.dataset.skillId === skillId);
  if (!btn) throw new Error("Missing Test run button for organize-inbox");
  if (btn.textContent !== "Test run") throw new Error("Expected Test run label, got " + btn.textContent);

  // 1. Live dry-run preview against loopback model server (with XSS probe subject).
  btn.click();
  await waitFor(() => document.querySelector("#agent-result .dry-run-badge"), "dry-run preview rendered");
  const resultEl = document.getElementById("agent-result");
  const text = resultEl.textContent || "";
  if (!text.includes("1 matched") || !text.includes("1 skipped")) throw new Error("Unexpected counts: " + text);
  if (!text.includes("Propose move / label → Urgent Bills")) throw new Error("Missing proposed action: " + text);
  if (!text.includes("Run background AI")) throw new Error("Missing automaticConsentReady note: " + text);
  if (resultEl.querySelector("img") || window.__xss) throw new Error("XSS probe executed or rendered img!");
  const details = resultEl.querySelector("details.dry-run-skipped");
  if (!details || !details.textContent.includes("Promotional newsletter")) throw new Error("Missing skipped reason");

  // 2. Mid-flight cancellation via Cancel test button.
  btn.click();
  await waitFor(() => btn.textContent === "Cancel test", "Cancel test toggle");
  await sleep(150);
  const cancelStart = Date.now();
  btn.click();
  await waitFor(() => btn.textContent === "Test run" && /cancelled/i.test(resultEl.textContent || ""), "cancel settled");
  const cancelMs = Date.now() - cancelStart;
  if (cancelMs > 500) throw new Error("Cancel took too long: " + cancelMs + "ms");
  await sleep(100);

  // 3. Revoked consent fails closed with Open AI Settings button.
  btn.click();
  await waitFor(() => /AI data permission|unavailable or revoked/i.test(resultEl.textContent || ""), "consent fail-closed");
  const openAiBtn = [...resultEl.querySelectorAll("button")].find((b) => b.textContent === "Open AI Settings");
  if (!openAiBtn) throw new Error("Missing Open AI Settings button on consent refusal");

  let axeViolations = null;
  if (typeof window.axe?.run === "function") {
    const audit = await window.axe.run(document.getElementById("agent-result"), {
      runOnly: { type: "tag", values: ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] },
    });
    axeViolations = audit.violations.map((v) => v.id);
    if (axeViolations.length) throw new Error("axe violations: " + axeViolations.join(", "));
  }
  return { ok: true, cancelMs, xssSafe: true, axeViolations };
}

async function main() {
  if (!fs.existsSync(binary) || process.env.MORROW_REBUILD_MACOS === "1") {
    execFileSync("cargo", ["build", "--locked", "--manifest-path", path.join(crate, "Cargo.toml")], { cwd: root, env: envBase, stdio: "inherit" });
  }
  const stage = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-dryrun-stage-"));
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-dev-profile-dryrun-"));
  const storeUuid = storeUuidFor(profile);
  let hitCount = 0;
  let hitsAfterRevoke = 0;
  let revoked = false;
  const server = http.createServer((req, res) => {
    let body = "";
    req.on("data", (c) => { body += c; });
    req.on("end", () => {
      hitCount += 1;
      if (revoked) hitsAfterRevoke += 1;
      if (hitCount === 2) {
        const timer = setTimeout(() => { if (!res.writableEnded) res.writeHead(200).end("{}"); }, 4000);
        res.on("close", () => {
          clearTimeout(timer);
          revoked = true;
          fs.writeFileSync(path.join(profile, "ai-consent.json"), JSON.stringify({ format: "ai-background-v1", revoked: true }), { mode: 0o600 });
        });
        return;
      }
      const content = JSON.stringify({
        title: "Organize Inbox",
        summary: "Matched 1 bill and skipped 1 newsletter.",
        sections: [],
        drafts: [],
        moves: [{ messageId: "m-bill", labelName: "Urgent Bills", reason: "Due Friday" }],
        followUps: [],
        skipped: [{ messageId: "m-news", reason: "Promotional newsletter." }],
      });
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ choices: [{ message: { content } }] }));
    });
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  try {
    for (const name of ["renderer", "shared", "resources", "rust/desktop-macos/src", "rust/desktop-fixture"]) {
      fs.cpSync(path.join(root, name), path.join(stage, name), { recursive: true });
    }
    fs.copyFileSync(path.join(root, "package.json"), path.join(stage, "package.json"));
    generateFeatureCatalog(path.join(stage, "renderer/features"), path.join(stage, "renderer/features-catalog.js"));
    const { dbPath, agentPath } = seedFixture(profile);
    const dbHashBefore = sha256(dbPath);
    const agentHashBefore = sha256(agentPath);
    fs.writeFileSync(path.join(profile, "ai.json"), JSON.stringify({ authMode: "api_key", baseUrl: `http://127.0.0.1:${server.address().port}/v1`, model: "dry-run-smoke", apiKey: "sk-smoke" }), { mode: 0o600 });
    fs.writeFileSync(path.join(profile, "ai-consent.json"), JSON.stringify({ id: "c-1", format: "ai-background-v1", background: false }), { mode: 0o600 });
    fs.writeFileSync(path.join(stage, "rust/desktop-macos/src/live-smoke.js"), `return (${nativeScenario})();\n`);
    const { stdout } = await promisify(execFile)(binary, [stage, "--live-profile", profile, "--smoke"], {
      cwd: root, env: { ...process.env, MORROW_MAIL_SECRETS: "memory", MORROW_AI_CONFIG_DIR: profile }, timeout: 60_000,
    });
    assert.equal(sha256(dbPath), dbHashBefore, "mail.sqlite SHA-256 changed during dry run");
    assert.equal(sha256(agentPath), agentHashBefore, "agent.json SHA-256 changed during dry run");
    assert.equal(hitsAfterRevoke, 0, `expected 0 HTTP hits after consent revoke, got ${hitsAfterRevoke}`);
    console.log(JSON.stringify({ ok: true, hitCount, hitsAfterRevoke, dbUnchanged: true, agentUnchanged: true, stdout: stdout.trim() }));
  } finally {
    server.close();
    fs.rmSync(stage, { recursive: true, force: true });
    fs.rmSync(profile, { recursive: true, force: true });
    for (const u of [storeUuid.toUpperCase(), storeUuid.toLowerCase()]) { const d = path.join(os.homedir(), "Library", "WebKit", "morrow-webview", "WebsiteDataStore", u); if (fs.existsSync(d)) fs.rmSync(d, { recursive: true, force: true }); }
  }
}
main().catch((err) => { console.error(err); process.exit(1); });
