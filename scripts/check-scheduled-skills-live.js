"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

assert.equal(process.platform, "darwin", "Run on macOS");

const root = path.resolve(__dirname, "..");
const crate = "rust/desktop-macos";
const manifest = path.join(crate, "Cargo.toml");
const target = resolveTargetDir(root, crate);
const binary = path.join(target, "debug", "morrow-desktop-macos");
const env = { ...process.env, CARGO_TARGET_DIR: target, CARGO_INCREMENTAL: "0" };

function sha256Hex(input) {
  return createHash("sha256").update(input).digest("hex");
}

function storeUuidFor(profileDir) {
  const real = fs.realpathSync.native(profileDir);
  const digest = createHash("sha256")
    .update("morrow-mail-wkwebsitedatastore-v1:")
    .update(real)
    .digest();
  digest[6] = (digest[6] & 0x0f) | 0x50;
  digest[8] = (digest[8] & 0x3f) | 0x80;
  const hex = digest.subarray(0, 16).toString("hex");
  return [
    hex.slice(0, 8),
    hex.slice(8, 12),
    hex.slice(12, 16),
    hex.slice(16, 20),
    hex.slice(20, 32),
  ].join("-");
}

function seedMailDb(profileDir) {
  const dbPath = path.join(profileDir, "mail.sqlite");
  const sql = `
CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT);
CREATE TABLE messages (
  id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
  sender TEXT, from_email TEXT, from_name TEXT, to_json TEXT, date TEXT,
  unread INTEGER, thread_id TEXT, snippet TEXT, date_ts INTEGER
);
INSERT INTO accounts (id, email, label, profile) VALUES ('acc-1', 'me@example.test', 'Work', 'work');
INSERT INTO folders (account_id, path, name) VALUES ('acc-1', 'INBOX', 'Inbox');
INSERT INTO messages VALUES ('m-1', 'acc-1', 'INBOX', 'Budget Review', 'ada@example.test', 'ada@example.test', 'Ada', '["me@example.test"]', '2026-12-01T09:00:00Z', 1, 'th-1', 'Please check Q4 budget.', 1796115600000);
`;
  execFileSync("python3", ["-c", "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.executescript(sys.stdin.read()); c.commit(); c.close()", dbPath], {
    input: sql,
    stdio: ["pipe", "pipe", "pipe"],
  });
}

function writeConsent(profileDir, baseUrl, background) {
  const dest = `${baseUrl}/chat/completions`;
  const fp = sha256Hex(JSON.stringify(["scoped-ai-use-v1", "api_key", dest, "live-smoke", "", "smoke-key"]));
  fs.writeFileSync(
    path.join(profileDir, "ai-consent.json"),
    JSON.stringify({
      id: "grant-smoke",
      format: "ai-background-v1",
      background,
      manual: true,
      scopes: { core: 1, timeline: 1, case: 1, background: background ? 1 : 0 },
      fingerprint: fp,
    }),
    { mode: 0o600 },
  );
}

function setDueSchedule(profileDir, offsetMs) {
  const agentPath = path.join(profileDir, "agent.json");
  const agent = fs.existsSync(agentPath)
    ? JSON.parse(fs.readFileSync(agentPath, "utf8"))
    : { installedSkillIds: ["organize-inbox"], runs: [], precheckRuns: [], proposals: [], todos: {}, schedules: [] };
  const iso = new Date(Date.now() + offsetMs).toISOString();
  if (!agent.schedules || agent.schedules.length === 0) {
    agent.schedules = [{
      skillId: "organize-inbox",
      kind: "interval",
      everyMinutes: 15,
      cron: "",
      paused: false,
      nextRunAt: iso,
      lastRunAt: "",
      lastError: "",
      contactEmail: "",
      revision: "rev-live-smoke-1",
    }];
  } else {
    agent.schedules[0].nextRunAt = iso;
  }
  fs.writeFileSync(agentPath, JSON.stringify(agent), { mode: 0o600 });
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function waitFor(predicate, timeoutMs, label) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await sleep(100);
  }
  throw new Error(`Timed out waiting for ${label}`);
}

async function runPhase({ profileDir, homeDir, waitCond, label }) {
  const childEnv = {
    ...env,
    HOME: homeDir,
    MORROW_MAIL_SECRETS: "memory",
    MORROW_AI_CONFIG_DIR: profileDir,
  };
  const proc = spawn(binary, [root, "--live-profile", profileDir], {
    cwd: root,
    env: childEnv,
    stdio: ["ignore", "pipe", "pipe"],
  });
  let stderr = "";
  proc.stderr.on("data", (d) => { stderr += d.toString(); });
  let childPid = null;
  try {
    await waitFor(() => {
      try {
        const out = execFileSync("pgrep", ["-P", String(proc.pid)], { encoding: "utf8" }).trim();
        const pids = out.split(/\s+/).filter(Boolean);
        if (pids.length === 1) {
          childPid = Number(pids[0]);
          return true;
        }
      } catch {}
      return false;
    }, 10_000, `${label}: morrow-webview child`).catch((err) => {
      throw new Error(`${err.message}${stderr ? ` (stderr: ${stderr.trim()})` : ""}`);
    });
    await waitFor(waitCond, 15_000, label);
  } catch (err) {
    if (stderr) process.stderr.write(`[${label} stderr]\n${stderr}\n`);
    throw err;
  } finally {
    try { proc.kill("SIGTERM"); } catch {}
    await new Promise((resolve) => {
      const t = setTimeout(() => {
        try { proc.kill("SIGKILL"); } catch {}
        resolve();
      }, 5000);
      proc.once("exit", () => { clearTimeout(t); resolve(); });
    });
    if (childPid) {
      await waitFor(() => {
        try { process.kill(childPid, 0); return false; } catch { return true; }
      }, 5000, `${label}: orphan morrow-webview exit`).catch(() => {
        try { process.kill(childPid, "SIGKILL"); } catch {}
      });
    }
  }
  assert.ok(!fs.existsSync(path.join(profileDir, "secrets")), `${label}: must not create secrets vault dir`);
  return stderr;
}

async function main() {
  if (!fs.existsSync(binary) || process.env.MORROW_REBUILD_MACOS === "1") {
    execFileSync("cargo", ["build", "--locked", "--manifest-path", manifest], { cwd: root, env, stdio: "inherit" });
  }
  let hits = 0;
  const server = http.createServer((req, res) => {
    let body = "";
    req.on("data", (c) => { body += c.toString(); });
    req.on("end", () => {
      hits += 1;
      const content = JSON.stringify({
        title: "Organize Inbox",
        summary: "Move Q4 budget mail.",
        sections: [{ title: "Actions", items: ["File m-1"] }],
        drafts: [],
        moves: [{ messageId: "m-1", labelName: "Planning", reason: "Budget" }],
        followUps: [],
      });
      const resp = JSON.stringify({ choices: [{ message: { content } }] });
      res.writeHead(200, { "content-type": "application/json", "content-length": Buffer.byteLength(resp) });
      res.end(resp);
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const baseUrl = `http://127.0.0.1:${port}/v1`;
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-dev-profile-sched-"));
  const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-sched-home-"));
  const storeUuid = storeUuidFor(profileDir);

  try {
    seedMailDb(profileDir);
    const writeAiJson = () => {
      fs.writeFileSync(
        path.join(profileDir, "ai.json"),
        JSON.stringify({ authMode: "api_key", baseUrl, model: "live-smoke", apiKey: "smoke-key" }),
        { mode: 0o600 },
      );
    };
    writeAiJson();
    writeConsent(profileDir, baseUrl, true);
    setDueSchedule(profileDir, -60_000);

    // Phase 1: due schedule fires automatically in real macOS binary + WKWebView.
    await runPhase({
      profileDir,
      homeDir,
      label: "scheduled completed run",
      waitCond: () => {
        const agent = JSON.parse(fs.readFileSync(path.join(profileDir, "agent.json"), "utf8"));
        return (agent.runs || []).some((r) => r.triggerSource === "scheduled" && r.status === "completed");
      },
    });
    const after1 = JSON.parse(fs.readFileSync(path.join(profileDir, "agent.json"), "utf8"));
    assert.equal(hits, 1, `expected 1 model hit after phase 1, got ${hits}`);
    assert.equal(after1.schedules[0].revision, "rev-live-smoke-1");
    assert.ok(after1.schedules[0].lastScheduledInputHash);
    assert.ok(Date.parse(after1.schedules[0].nextRunAt) > Date.now() + 10 * 60_000);
    assert.equal(after1.proposals.length, 1);
    assert.equal(after1.proposals[0].runId, after1.runs[0].id);

    // Phase 2: unchanged repeat tick skips model (0 extra hits).
    // Re-seed ai.json because MORROW_MAIL_SECRETS=memory is process-scoped across restarts.
    writeAiJson();
    setDueSchedule(profileDir, -60_000);
    await runPhase({
      profileDir,
      homeDir,
      label: "unchanged_cache precheck",
      waitCond: () => {
        const agent = JSON.parse(fs.readFileSync(path.join(profileDir, "agent.json"), "utf8"));
        return (agent.precheckRuns || []).some((r) => r.reason === "unchanged_cache");
      },
    });
    assert.equal(hits, 1, `expected still 1 model hit after unchanged_cache, got ${hits}`);

    // Phase 3: background consent off blocks with 0 extra hits.
    writeAiJson();
    writeConsent(profileDir, baseUrl, false);
    setDueSchedule(profileDir, -60_000);
    await runPhase({
      profileDir,
      homeDir,
      label: "consent_required precheck",
      waitCond: () => {
        const agent = JSON.parse(fs.readFileSync(path.join(profileDir, "agent.json"), "utf8"));
        return (agent.precheckRuns || []).some((r) => r.reason === "consent_required");
      },
    });
    assert.equal(hits, 1, `expected still 1 model hit after consent_required, got ${hits}`);
    console.log(JSON.stringify({ ok: true, hits, phases: 3, profileCleaned: true }));
  } finally {
    server.close();
    fs.rmSync(profileDir, { recursive: true, force: true });
    fs.rmSync(homeDir, { recursive: true, force: true });
    const storeDir = path.join(os.homedir(), "Library", "WebKit", "morrow-webview", "WebsiteDataStore", storeUuid.toUpperCase());
    if (fs.existsSync(storeDir)) fs.rmSync(storeDir, { recursive: true, force: true });
    const storeDirLower = path.join(os.homedir(), "Library", "WebKit", "morrow-webview", "WebsiteDataStore", storeUuid.toLowerCase());
    if (fs.existsSync(storeDirLower)) fs.rmSync(storeDirLower, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
