#!/usr/bin/env node
"use strict";

/**
 * Unified W3-Cand verification harness covering Design Brief §5.1 Gate A-F
 * before switching installed macOS/Windows defaults to native Rust.
 */

const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const crypto = require("node:crypto");
const { once } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { performance } = require("node:perf_hooks");
const { DatabaseSync } = require("node:sqlite");
const { createLocalMessageLinks } = require("../host/local-message-link");
const { createGate } = require("../host/update-quiescence");
const { macZipName } = require("../host/update-manifest");

const ROOT = path.resolve(__dirname, "..");
const ALL_GATES = ["A", "B", "C", "D", "E", "F"];
const ELECTRON_BASELINE_RSS_MIB = {
  macos: 553.75,
  windows: 423.22,
};

function parseArgs(argv) {
  const opts = {
    platform: "auto",
    gates: new Set(ALL_GATES),
    scale: "10k",
    dryCheck: false,
    jsonOut: null,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--platform" && argv[i + 1]) {
      opts.platform = argv[++i];
    } else if (arg.startsWith("--platform=")) {
      opts.platform = arg.slice("--platform=".length);
    } else if (arg === "--gates" && argv[i + 1]) {
      opts.gates = parseGates(argv[++i]);
    } else if (arg.startsWith("--gates=")) {
      opts.gates = parseGates(arg.slice("--gates=".length));
    } else if (arg === "--scale" && argv[i + 1]) {
      opts.scale = argv[++i];
    } else if (arg.startsWith("--scale=")) {
      opts.scale = arg.slice("--scale=".length);
    } else if (arg === "--dry-check") {
      opts.dryCheck = true;
    } else if (arg === "--json-out" && argv[i + 1]) {
      opts.jsonOut = path.resolve(argv[++i]);
    } else if (arg.startsWith("--json-out=")) {
      opts.jsonOut = path.resolve(arg.slice("--json-out=".length));
    } else {
      throw new Error(
        "Usage: node scripts/check-rust-installed-default.cjs [--platform macos|windows|auto] [--gates A,B,C,D,E,F] [--scale 10k|100k] [--dry-check] [--json-out PATH]",
      );
    }
  }
  if (!["macos", "windows", "auto"].includes(opts.platform)) {
    throw new Error(`Unsupported --platform: ${opts.platform}`);
  }
  if (!["10k", "100k"].includes(opts.scale)) {
    throw new Error(`Unsupported --scale: ${opts.scale}`);
  }
  return opts;
}

function parseGates(raw) {
  const tokens = raw
    .split(",")
    .map((item) => item.trim().toUpperCase())
    .filter(Boolean);
  assert.ok(tokens.length > 0, "At least one gate must be specified in --gates");
  for (const gate of tokens) {
    assert.ok(ALL_GATES.includes(gate), `Unknown gate "${gate}" (expected A..F)`);
  }
  return new Set(tokens);
}

function resolveHostPlatform() {
  if (process.platform === "darwin") return "macos";
  if (process.platform === "win32") return "windows";
  return "linux";
}

function resolveTargetPlatform(requested) {
  if (requested !== "auto") return requested;
  return resolveHostPlatform();
}

function sha256File(filePath) {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

function runScript(label, scriptRel, args = [], options = {}) {
  const res = spawnSync(process.execPath, [path.join(ROOT, scriptRel), ...args], {
    cwd: ROOT,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
    timeout: options.timeout || 600_000,
    env: options.env || process.env,
  });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    throw new Error(`${label} failed (exit ${res.status}): ${(res.stderr || res.stdout || "").slice(-800)}`);
  }
  return res;
}

function cleanHostEnv(homeDir, tmpDir) {
  if (process.platform === "win32") {
    const sysRoot = process.env.SystemRoot || "C:\\Windows";
    return {
      PATH: `${sysRoot}\\System32;${sysRoot}`,
      SystemRoot: sysRoot,
      HOME: homeDir,
      USERPROFILE: homeDir,
      APPDATA: homeDir,
      LOCALAPPDATA: homeDir,
      TMPDIR: tmpDir,
      TMP: tmpDir,
      TEMP: tmpDir,
      LANG: "C.UTF-8",
      LC_ALL: "C.UTF-8",
    };
  }
  return {
    PATH: "/usr/bin:/bin",
    HOME: homeDir,
    TMPDIR: tmpDir,
    TMP: tmpDir,
    TEMP: tmpDir,
    LANG: "C.UTF-8",
    LC_ALL: "C.UTF-8",
  };
}

function assertCleanPathNoNodeOrElectron(env) {
  const probe = process.platform === "win32" ? "where.exe" : "which";
  for (const runtime of ["node", "electron"]) {
    const res = spawnSync(probe, [runtime], { env, encoding: "utf8", windowsHide: true });
    assert.notEqual(res.status, 0, `Clean-host PATH exposed ${runtime}: ${res.stdout}`);
  }
}

const SYNTHETIC_MSG1_SUBJECT = "Quarterly Invoice — Gate Verify Synthetic Notice";

function seedSyntheticLiveProfile(profileDir) {
  fs.mkdirSync(profileDir, { recursive: true, mode: 0o700 });
  const dbPath = path.join(profileDir, "mail.sqlite");
  const db = new DatabaseSync(dbPath);
  try {
    db.exec(`
      CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
      INSERT INTO morrow_storage VALUES (1, '01234567-89ab-cdef-0123-456789abcdef', 1);
      CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
      INSERT INTO accounts VALUES ('syn-live', 'owner@example.invalid', 'Synthetic Live', 'custom');
      CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
      INSERT INTO folders VALUES ('syn-live', 'INBOX', 'Inbox', 'inbox');
      CREATE TABLE messages (
        id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
        from_addr TEXT, from_address TEXT, from_display_name TEXT,
        date_iso TEXT, date_source TEXT, list_sort_ts INTEGER, unread INTEGER,
        has_body INTEGER, body_complete INTEGER, body_warning TEXT,
        thread_id TEXT, snippet TEXT, text_body TEXT, html_body TEXT,
        to_json TEXT, cc_json TEXT, bcc_json TEXT, attachments_json TEXT,
        is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT
      );
      CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
      INSERT INTO messages VALUES (
        'msg-1', 'syn-live', 'INBOX', '${SYNTHETIC_MSG1_SUBJECT}',
        'sender@example.invalid', 'sender@example.invalid', 'Sender',
        '2026-12-06T01:00:00Z', 'header', 1796518800000, 1, 1, 1, '',
        'thr-gate', 'Synthetic snippet body.', 'Synthetic plain text body.', NULL,
        '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<gate-msg-1@example.invalid>', NULL
      );
      INSERT INTO message_fts VALUES ('synthetic', 'msg-1', 'subject');
    `);
  } finally {
    db.close();
  }
  return dbPath;
}

function seedStartupRecoveryFixture(profileDir) {
  const canonProfile = fs.realpathSync.native(profileDir);
  const staging = path.join(canonProfile, ".morrow-update-v9.9.9");
  const targetApp = path.join(canonProfile, "Morrow Mail.app");
  fs.mkdirSync(path.join(staging, "previous.app", "Contents"), { recursive: true, mode: 0o700 });
  fs.writeFileSync(path.join(staging, "previous.app", "Contents", "marker.txt"), "restored-bundle");
  fs.writeFileSync(
    path.join(staging, "journal.json"),
    JSON.stringify({
      state: "swapping",
      version: "9.9.9",
      target: targetApp,
      sha256: "00".repeat(32),
      size: 100,
      bytesWritten: 100,
    }),
    { mode: 0o600 },
  );
  return { staging, targetApp };
}

function mintSyntheticLiveLink(profileDir) {
  const proof = crypto
    .createHash("sha256")
    .update(
      JSON.stringify([
        "syn-live",
        "msg-1",
        "INBOX",
        "<gate-msg-1@example.invalid>",
        SYNTHETIC_MSG1_SUBJECT,
        "Synthetic plain text body.",
        null,
      ]),
    )
    .digest("hex");
  fs.writeFileSync(
    path.join(profileDir, "local-message-link.key"),
    crypto.randomBytes(32),
    { mode: 0o600 },
  );
  const links = createLocalMessageLinks({
    profileDir,
    readProof: (target) =>
      target.accountId === "syn-live" && target.messageId === "msg-1" ? proof : null,
  });
  const uri = links.mint({ accountId: "syn-live", messageId: "msg-1" });
  assert.ok(uri && uri.startsWith("morrow-message://open/v1/"));
  return uri;
}

function readProcessTreeRssBytesMac(rootPid) {
  const res = spawnSync("/bin/ps", ["-axo", "pid=,ppid=,rss="], { encoding: "utf8" });
  if (res.status !== 0) return { totalBytes: 0, treePids: [] };
  const rows = res.stdout
    .split(/\r?\n/)
    .map((line) => line.trim().split(/\s+/).map(Number))
    .filter((parts) => parts.length === 3 && Number.isFinite(parts[0]) && parts[0] > 0);
  const childrenByParent = new Map();
  const rssByPid = new Map();
  for (const [pid, ppid, rssKb] of rows) {
    rssByPid.set(pid, rssKb * 1024);
    if (!childrenByParent.has(ppid)) childrenByParent.set(ppid, []);
    childrenByParent.get(ppid).push(pid);
  }
  const seen = new Set([rootPid]);
  const stack = [rootPid];
  let total = 0;
  while (stack.length > 0) {
    const pid = stack.pop();
    total += rssByPid.get(pid) || 0;
    for (const child of childrenByParent.get(pid) || []) {
      if (!seen.has(child)) {
        seen.add(child);
        stack.push(child);
      }
    }
  }
  return { totalBytes: total, treePids: [...seen] };
}

async function launchBundledAppAndMeasure(appExe, args, env) {
  const start = performance.now();
  const child = spawn(appExe, args, {
    cwd: ROOT,
    env,
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  });
  let stderr = "";
  let stdout = "";
  let peakRssBytes = 0;
  let treePids = [];

  child.stdout.on("data", (chunk) => {
    stdout += chunk.toString("utf8");
  });
  child.stderr.on("data", (chunk) => {
    stderr += chunk.toString("utf8");
  });

  const sampler = setInterval(() => {
    if (process.platform === "darwin" && child.pid) {
      const sample = readProcessTreeRssBytesMac(child.pid);
      if (sample.totalBytes > peakRssBytes) {
        peakRssBytes = sample.totalBytes;
      }
      for (const p of sample.treePids) {
        if (!treePids.includes(p)) treePids.push(p);
      }
    }
  }, 40);

  const timeout = setTimeout(() => {
    try {
      child.kill("SIGKILL");
    } catch {}
  }, 45_000);

  try {
    const [code, signal] = await once(child, "close");
    const elapsedMs = Math.round((performance.now() - start) * 100) / 100;
    assert.equal(signal, null, `App terminated with signal ${signal}: ${stderr}`);
    assert.equal(code, 0, `App exited with status ${code}: ${stderr}`);

    // Verify no orphan child processes from the launched tree remain alive.
    for (const pid of treePids) {
      let alive = false;
      try {
        process.kill(pid, 0);
        alive = true;
      } catch {}
      assert.equal(alive, false, `Orphan process remained after exit: pid=${pid}`);
    }

    return {
      elapsedMs,
      peakRssBytes,
      peakRssMiB: Math.round((peakRssBytes / (1024 * 1024)) * 100) / 100,
      stdout,
      stderr,
    };
  } finally {
    clearInterval(sampler);
    clearTimeout(timeout);
  }
}

async function runGateA(targetPlatform, opts) {
  if (opts.dryCheck) {
    const { verifyWindowsContracts } = require("./check-rust-native-installers.cjs");
    const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8"));
    const win = await verifyWindowsContracts(pkg.version);
    return {
      gate: "A",
      status: "pass-dry",
      windowsContracts: win,
      macosPack: "skipped (--dry-check)",
    };
  }

  const res = runScript("Gate A (check-rust-native-installers.cjs)", "scripts/check-rust-native-installers.cjs");
  const parsed = JSON.parse(res.stdout.trim());
  assert.equal(parsed.ok, true);

  const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8"));
  const outDir = path.join(ROOT, "dist", "rust-candidate");
  let macosArtifact = null;
  let windowsArtifact = null;
  let status = "deferred";
  let windowsInstallerBuild = "dry-contracts-only (requires Windows x64 runner)";

  if (targetPlatform === "macos" && process.platform === "darwin" && process.arch === "arm64") {
    const zipPath = path.join(outDir, macZipName("arm64"));
    const { verifyReleaseMacos } = require("./verify-release-macos");
    const releaseCheck = await verifyReleaseMacos({ artifact: zipPath, version: pkg.version });
    assert.equal(releaseCheck.integrity, "verified");
    macosArtifact = {
      zipName: path.basename(zipPath),
      sha256: sha256File(zipPath),
      sizeBytes: fs.statSync(zipPath).size,
      verifyReleaseMacos: releaseCheck,
      codesign: parsed.macosGateA?.codesign,
      crateNoticeCount: parsed.macosGateA?.crateNoticeCount,
    };
    status = "pass";
  } else if (targetPlatform === "windows" && process.platform === "win32") {
    const { packNativeWindows, SETUP_NAME } = require("./pack-native-windows");
    const { verifyBlockmapAndFeed } = require("./check-rust-native-installers.cjs");
    const winPacked = await packNativeWindows({ outDir, version: pkg.version });
    assert.ok(fs.existsSync(winPacked.portablePath), `Missing portable Windows executable: ${winPacked.portablePath}`);
    const feedCheck = verifyBlockmapAndFeed({
      artifactPath: winPacked.setupPath,
      blockmapPath: winPacked.blockmapPath,
      feedPath: winPacked.feedPath,
      version: pkg.version,
      primaryName: SETUP_NAME,
    });
    windowsArtifact = {
      setupName: path.basename(winPacked.setupPath),
      setupSha256: sha256File(winPacked.setupPath),
      portableName: path.basename(winPacked.portablePath),
      portableSha256: sha256File(winPacked.portablePath),
      feedCheck,
    };
    windowsInstallerBuild = "executed";
    status = "pass";
  }

  return {
    gate: "A",
    status,
    platform: targetPlatform,
    windowsContracts: parsed.windowsContracts,
    macosArtifact,
    windowsArtifact,
    windowsInstallerBuild,
  };
}

async function runGateB(targetPlatform, opts) {
  if (opts.dryCheck) {
    return {
      gate: "B",
      status: "pass-dry",
      notes: "Clean-host bundled binary & loopback MCP deferred to non-dry execution",
    };
  }

  const cleanRes = runScript("Gate B (check-rust-clean-host-cutover.cjs)", "scripts/check-rust-clean-host-cutover.cjs");
  assert.ok(cleanRes.stdout.includes("rust-clean-host-cutover-ok"));

  let bundledAppCheck = "deferred (requires darwin arm64 packed bundle)";
  let status = "deferred";
  if (targetPlatform === "macos" && process.platform === "darwin" && process.arch === "arm64") {
    const packedAppExe = path.join(
      ROOT,
      "dist",
      "rust-candidate",
      "mac-arm64",
      "Morrow Mail.app",
      "Contents",
      "MacOS",
      "morrow-desktop-macos",
    );
    const packedMcpExe = path.join(path.dirname(packedAppExe), "morrow-mcp-native");
    assert.ok(fs.existsSync(packedAppExe), `Missing packed macOS launcher at ${packedAppExe} (run Gate A first)`);
    assert.ok(fs.existsSync(packedMcpExe), `Missing packed morrow-mcp-native at ${packedMcpExe}`);

    const tmpRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-b-")));
    const profileDir = fs.realpathSync.native(fs.mkdtempSync(path.join(tmpRoot, "morrow-dev-profile-gateb-")));
    try {
      const homeDir = path.join(tmpRoot, "home");
      fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
      const env = cleanHostEnv(homeDir, tmpRoot);
      assertCleanPathNoNodeOrElectron(env);

      const dbPath = seedSyntheticLiveProfile(profileDir);
      const beforeSha = sha256File(dbPath);
      const { targetApp } = seedStartupRecoveryFixture(profileDir);
      const uri = mintSyntheticLiveLink(profileDir);

      const launch = await launchBundledAppAndMeasure(
        packedAppExe,
        ["--live-profile", profileDir, "--smoke", uri],
        env,
      );
      assert.ok(
        launch.stderr.includes("WKWebView PDF preview, navigation and cancel passed"),
        "Packed bundle did not pass WKWebView smoke check",
      );
      assert.ok(
        launch.stderr.includes("Live cold-start URL and journal recovery passed"),
        "Packed bundle did not pass cold-start morrow-message:// activation",
      );
      assert.equal(fs.readFileSync(path.join(targetApp, "Contents", "marker.txt"), "utf8"), "restored-bundle");
      assert.equal(sha256File(dbPath), beforeSha, "Gate B live smoke mutated synthetic mail.sqlite");
      assert.equal(
        launch.stderr.includes("Gate Verify Synthetic Notice"),
        false,
        "App stderr must not leak synthetic email subject",
      );

      // Verify bundled morrow-mcp-native runs cleanly under zero-Node PATH.
      const mcpCheck = spawnSync(packedMcpExe, ["--help"], {
        env,
        encoding: "utf8",
        timeout: 10_000,
      });
      assert.equal(mcpCheck.error, undefined, `morrow-mcp-native spawn error: ${mcpCheck.error?.message}`);
      assert.equal(mcpCheck.signal, null, `morrow-mcp-native terminated by signal ${mcpCheck.signal}`);
      assert.ok((mcpCheck.stderr || "").includes("--token-file"), `Unexpected morrow-mcp-native stderr: ${mcpCheck.stderr}`);

      bundledAppCheck = {
        appExe: "dist/rust-candidate/mac-arm64/Morrow Mail.app/Contents/MacOS/morrow-desktop-macos",
        mcpExe: "dist/rust-candidate/mac-arm64/Morrow Mail.app/Contents/MacOS/morrow-mcp-native",
        cleanPathVerified: true,
        wkwebviewAndPdfOk: true,
        morrowMessageActivationOk: true,
        mailDbHashUnchanged: true,
      };
      status = "pass";
    } finally {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  } else if (targetPlatform === "windows") {
    bundledAppCheck = "deferred (requires packaged Windows runner verification)";
  }

  return {
    gate: "B",
    status,
    platform: targetPlatform,
    cleanHostMcpCutover: "passed",
    bundledAppCheck,
  };
}

async function runGateC(targetPlatform, opts) {
  if (opts.dryCheck) {
    const benchRes = runScript("Gate C dry-check (bench --smoke)", "scripts/bench-rust-baseline.cjs", ["--smoke"]);
    assert.ok(benchRes.stdout.length > 0);
    return {
      gate: "C",
      status: "pass-dry",
      scale: "smoke",
      electronBaselineMiB: ELECTRON_BASELINE_RSS_MIB[targetPlatform] || ELECTRON_BASELINE_RSS_MIB.macos,
    };
  }

  const benchArgs = opts.scale === "100k" ? ["--scale", "100k"] : [];
  const benchRes = runScript(
    `Gate C (bench-rust-baseline.cjs ${opts.scale})`,
    "scripts/bench-rust-baseline.cjs",
    benchArgs,
    { timeout: 900_000 },
  );
  const kernelDigests = {};
  let benchDesktop = null;
  for (const line of benchRes.stdout.split(/\r?\n/)) {
    if (!line.startsWith("{")) continue;
    const obj = JSON.parse(line);
    if (obj.name && obj.sha256) kernelDigests[obj.name] = obj.sha256;
    if (obj.desktop) benchDesktop = obj.desktop;
  }
  assert.equal(Object.keys(kernelDigests).length, 12, `Expected 12 kernel SHA-256 checksums, got ${Object.keys(kernelDigests).length}`);

  let packagedLaunchMetrics = null;
  let status = "deferred";
  if (targetPlatform === "macos" && process.platform === "darwin" && process.arch === "arm64") {
    const packedAppExe = path.join(
      ROOT,
      "dist",
      "rust-candidate",
      "mac-arm64",
      "Morrow Mail.app",
      "Contents",
      "MacOS",
      "morrow-desktop-macos",
    );
    assert.ok(fs.existsSync(packedAppExe), `Missing packed macOS bundle at ${packedAppExe} (run Gate A first)`);
    const tmpRoot = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-c-")));
    try {
      const homeDir = path.join(tmpRoot, "home");
      fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
      const env = cleanHostEnv(homeDir, tmpRoot);
      const cold = await launchBundledAppAndMeasure(packedAppExe, ["--smoke"], env);
      const warm = await launchBundledAppAndMeasure(packedAppExe, ["--smoke"], env);
      const baselineMiB = ELECTRON_BASELINE_RSS_MIB.macos;
      assert.ok(
        cold.peakRssBytes > 0 && warm.peakRssBytes > 0,
        `Expected positive sampled RSS bytes, got cold=${cold.peakRssBytes}, warm=${warm.peakRssBytes}`,
      );
      assert.ok(
        cold.peakRssMiB <= baselineMiB && warm.peakRssMiB <= baselineMiB,
        `Native RSS (${cold.peakRssMiB}/${warm.peakRssMiB} MiB) exceeded Electron baseline (${baselineMiB} MiB)`,
      );
      packagedLaunchMetrics = {
        coldElapsedMs: cold.elapsedMs,
        coldPeakRssMiB: cold.peakRssMiB,
        warmElapsedMs: warm.elapsedMs,
        warmPeakRssMiB: warm.peakRssMiB,
        electronBaselineMiB: baselineMiB,
        zeroOrphanProcesses: true,
      };
      status = "pass";
    } finally {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  }

  return {
    gate: "C",
    status,
    platform: targetPlatform,
    scale: opts.scale,
    kernelChecksumCount: Object.keys(kernelDigests).length,
    kernelDigests,
    benchDesktop,
    packagedLaunchMetrics,
  };
}

function buildLegacyCutoverBinary() {
  const manifest = path.join(ROOT, "rust/startup-upgrade-fixture/Cargo.toml");
  execFileSync(
    process.env.CARGO || "cargo",
    ["build", "--locked", "--offline", "--manifest-path", manifest, "--example", "legacy_cutover"],
    { cwd: ROOT, stdio: "inherit" },
  );
  const suffix = process.platform === "win32" ? ".exe" : "";
  return path.join(ROOT, "rust/startup-upgrade-fixture/target/debug/examples", `legacy_cutover${suffix}`);
}

function seedAndUpgradeSyntheticProfile(legacyBin, profileDir) {
  fs.mkdirSync(profileDir, { recursive: true, mode: 0o700 });
  const seed = spawnSync(legacyBin, ["seed-legacy", profileDir], { encoding: "utf8" });
  assert.equal(seed.status, 0, seed.stderr);

  fs.mkdirSync(path.join(profileDir, "mail", "local", "Receipts"), { recursive: true, mode: 0o700 });
  fs.writeFileSync(
    path.join(profileDir, "mail", "local", "Receipts", "folder.json"),
    JSON.stringify({ name: "Receipts", path: "Receipts" }),
    { mode: 0o600 },
  );
  fs.writeFileSync(
    path.join(profileDir, "settings.json"),
    JSON.stringify({
      version: 1,
      theme: "light",
      accent: "#193C34",
      timeFormat: "24h",
      brainRefreshCadence: "daily",
      brainCompose: {
        ccByDomain: {},
        bccByDomain: {},
        accounts: {
          "acc:gmail": {
            preferredFromAddress: "alias@example.invalid",
            aliases: [{ address: "alias@example.invalid", domain: "" }],
          },
        },
      },
    }),
    { mode: 0o600 },
  );

  const upg = spawnSync(legacyBin, ["upgrade-and-verify", profileDir], { encoding: "utf8" });
  assert.equal(upg.status, 0, upg.stderr);
  const out = JSON.parse(upg.stdout);
  assert.equal(out.ok, true);
  assert.equal(out.integrity, "ok");
  assert.equal(out.totalMessages, 3, `Expected 2 seed + 1 MORROWJ1 draft = 3, got ${out.totalMessages}`);
  assert.equal(out.replayedDrafts, 2);
  assert.equal(out.scheduledRowsPreserved, 2);
  assert.equal(out.legacyDpapiReadOnlyPreserved, true);
  assert.notEqual(out.v2CollisionFreePaths[0], out.v2CollisionFreePaths[1]);

  // Truncate already-verified MORROWJ1 journal so live_core opens the checkpointed DB cleanly,
  // then inject 320 legacy bulk synthetic emails (>=300) + live-smoke fixtures for Rust verification.
  const journalPath = path.join(profileDir, "mail.sqlite.journal");
  if (fs.existsSync(journalPath)) {
    fs.truncateSync(journalPath, 0);
  }

  const dbPath = path.join(profileDir, "mail.sqlite");
  const db = new DatabaseSync(dbPath);
  try {
    db.exec(`
      ALTER TABLE accounts ADD COLUMN label TEXT;
      ALTER TABLE accounts ADD COLUMN profile TEXT;
      ALTER TABLE folders ADD COLUMN well_known TEXT;
      ALTER TABLE messages ADD COLUMN from_address TEXT;
      ALTER TABLE messages ADD COLUMN from_display_name TEXT;
      ALTER TABLE messages ADD COLUMN date_source TEXT;
      ALTER TABLE messages ADD COLUMN unread INTEGER NOT NULL DEFAULT 0;
      ALTER TABLE messages ADD COLUMN has_body INTEGER NOT NULL DEFAULT 1;
      ALTER TABLE messages ADD COLUMN body_warning TEXT NOT NULL DEFAULT '';
      ALTER TABLE messages ADD COLUMN snippet TEXT NOT NULL DEFAULT '';
      ALTER TABLE messages ADD COLUMN to_json TEXT NOT NULL DEFAULT '[]';
      ALTER TABLE messages ADD COLUMN cc_json TEXT NOT NULL DEFAULT '[]';
      ALTER TABLE messages ADD COLUMN bcc_json TEXT NOT NULL DEFAULT '[]';
      ALTER TABLE messages ADD COLUMN attachments_json TEXT NOT NULL DEFAULT '[]';
      ALTER TABLE messages ADD COLUMN draft_pending INTEGER NOT NULL DEFAULT 0;
      ALTER TABLE messages ADD COLUMN rfc_message_id TEXT;
      ALTER TABLE messages ADD COLUMN in_reply_to TEXT;
      UPDATE accounts SET label = 'Legacy Gmail', profile = 'google' WHERE id = 'acc:gmail';
      UPDATE folders SET well_known = 'inbox' WHERE account_id = 'acc:gmail' AND path = 'INBOX';
      UPDATE folders SET well_known = 'drafts' WHERE account_id = 'acc:gmail' AND path = 'Drafts';
      UPDATE messages SET from_address = from_addr, from_display_name = 'Legacy Sender', date_source = 'header', unread = 0, has_body = 1, snippet = COALESCE(text_body, '') WHERE account_id = 'acc:gmail';

      INSERT INTO accounts (id, email, label, profile) VALUES ('syn-live', 'owner@example.invalid', 'Synthetic Live', 'custom');
      INSERT INTO folders (account_id, path, name, well_known) VALUES ('syn-live', 'INBOX', 'Inbox', 'inbox');
      INSERT INTO folders (account_id, path, name, well_known) VALUES ('syn-live', 'Archive', 'Archive', 'archive');
      INSERT INTO messages (
        id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, from_address, from_display_name,
        date_iso, date_source, list_sort_ts, unread, has_body, body_complete, body_warning, snippet, text_body, html_body,
        to_json, cc_json, bcc_json, attachments_json, is_draft, draft_pending, rfc_message_id, in_reply_to
      ) VALUES (
        'msg-1', 'syn-live', 'INBOX', 1, 1, 'thr-live', 'Quarterly Invoice — 東京 🌱',
        'alice@example.invalid', 'alice@example.invalid', 'Alice',
        '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '', 'Invoice attached',
        'Please review invoice #42.\nSecond line.', NULL,
        '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m1@example.invalid>', NULL
      ), (
        'msg-2', 'syn-live', 'Archive', 2, 1, 'thr-live', 'Followup Notes 東京',
        'bob@example.invalid', 'bob@example.invalid', 'Bob',
        '2026-08-05T12:00:00Z', 'header', 1785931200000, 0, 1, 1, '', 'Archived body',
        'Archived item body.', NULL,
        '["someone-else@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m2@example.invalid>', NULL
      ), (
        'msg-3', 'syn-live', 'INBOX', 3, 1, 'thr-msg-3', 'Incomplete Message',
        'carol@example.invalid', 'carol@example.invalid', 'Carol',
        '2026-07-15T09:00:00Z', 'header', 1784106000000, 1, 0, 0, '', '', '', NULL,
        '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m3@example.invalid>', NULL
      );
      INSERT INTO message_fts (term, message_id, field) VALUES
        ('quarterly', 'msg-1', 'subject'),
        ('invoice', 'msg-1', 'subject'),
        ('東京', 'msg-1', 'subject'),
        ('東京', 'msg-2', 'subject'),
        ('followup', 'msg-2', 'subject');
    `);

    db.exec("BEGIN");
    const insMsg = db.prepare(`
      INSERT INTO messages (
        id, account_id, folder_path, uid, uid_validity, thread_id, subject,
        from_addr, from_address, from_display_name, date_iso, date_source, list_sort_ts,
        unread, has_body, body_complete, body_warning, snippet, text_body, html_body, is_draft
      )
      VALUES (?, 'acc:gmail', 'INBOX', ?, 1, ?, ?, ?, ?, 'Peer', '2026-11-10T00:00:00Z', 'header', ?, 0, 1, 1, '', ?, ?, NULL, 0)
    `);
    const insDoc = db.prepare(
      "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?, ?, 'alpha@example.invalid', ?)",
    );
    const insTerm = db.prepare(
      "INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?, ?, 'subject')",
    );
    const insFts5 = db.prepare(
      "INSERT INTO message_fts5 (message_id, subject, body) VALUES (?, ?, ?)",
    );
    for (let i = 1; i <= 320; i += 1) {
      const id = `bulk-${String(i).padStart(4, "0")}`;
      const subj = `Legacy Synthetic Mail ${i} gatebulk`;
      const body = `Synthetic legacy message body ${i}`;
      insMsg.run(id, 100 + i, `th-bulk-${i % 40}`, subj, "peer@example.invalid", "peer@example.invalid", 1700000000 + i, body, body);
      insDoc.run(id, subj, body);
      insTerm.run("gatebulk", id);
      insFts5.run(id, subj, body);
    }
    db.exec("COMMIT");

    const ftsHit = db
      .prepare("SELECT COUNT(*) AS cnt FROM message_fts5 WHERE message_fts5 MATCH 'gatebulk'")
      .get();
    assert.equal(ftsHit.cnt, 320);
    const totalAfter = db.prepare("SELECT COUNT(*) AS cnt FROM messages").get();
    assert.equal(totalAfter.cnt, 325);
    const pragma = db.prepare("PRAGMA integrity_check").get();
    assert.equal(pragma.integrity_check, "ok");
  } finally {
    db.close();
  }
  const settings = JSON.parse(fs.readFileSync(path.join(profileDir, "settings.json"), "utf8"));
  assert.equal(settings.brainCompose.accounts["acc:gmail"].preferredFromAddress, "alias@example.invalid");
  assert.ok(fs.existsSync(path.join(profileDir, "mail", "local", "Receipts", "folder.json")));

  return { ...out, bulkMessagesVerified: 320, totalMessagesAfterBulk: 325 };
}

async function runGateD(opts, targetPlatform = resolveTargetPlatform(opts?.platform || "auto")) {
  if (opts.dryCheck) {
    runScript("Gate D dry-check (check-rust-upgrade-rollback.cjs)", "scripts/check-rust-upgrade-rollback.cjs");
    return { gate: "D", status: "pass-dry" };
  }
  const legacyBin = buildLegacyCutoverBinary();
  const tmpRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-d-")));
  const profileDir = fs.realpathSync.native(fs.mkdtempSync(path.join(tmpRoot, "morrow-dev-profile-gated-")));
  try {
    const result = seedAndUpgradeSyntheticProfile(legacyBin, profileDir);
    let rustLiveProfileSmoke = "deferred (requires darwin arm64 packed bundle)";
    let status = "deferred";

    if (targetPlatform === "macos" && process.platform === "darwin" && process.arch === "arm64") {
      const packedAppExe = path.join(
        ROOT,
        "dist",
        "rust-candidate",
        "mac-arm64",
        "Morrow Mail.app",
        "Contents",
        "MacOS",
        "morrow-desktop-macos",
      );
      assert.ok(fs.existsSync(packedAppExe), `Missing packed macOS launcher at ${packedAppExe} (run Gate A first)`);

      const dbPath = path.join(profileDir, "mail.sqlite");
      const upgradeDbPath = path.join(profileDir, "mail-body-upgrade.sqlite");
      const legacySecretPath = path.join(profileDir, "secrets", "morrow-mail_acc_gmail");
      const beforeMailSha = sha256File(dbPath);
      const beforeUpgradeSha = sha256File(upgradeDbPath);
      const beforeLegacySecretSha = sha256File(legacySecretPath);

      const homeDir = path.join(tmpRoot, "home");
      fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
      const env = cleanHostEnv(homeDir, tmpRoot);
      assertCleanPathNoNodeOrElectron(env);

      const launch = await launchBundledAppAndMeasure(
        packedAppExe,
        ["--live-profile", profileDir, "--smoke"],
        env,
      );
      assert.ok(
        launch.stderr.includes("Live non-credential Rust IPC handlers passed in WKWebView"),
        `Packed bundle did not pass Gate D live profile smoke: ${launch.stderr}`,
      );
      const combinedLogs = `${launch.stdout}\n${launch.stderr}`;
      for (const secretText of [
        "Legacy Synthetic Mail",
        "Synthetic legacy message body",
        "alias@example.invalid",
        "DPAPI_LEGACY_BLOB",
        "Quarterly Invoice",
      ]) {
        assert.equal(
          combinedLogs.includes(secretText),
          false,
          `Gate D Rust output leaked synthetic profile plaintext: ${secretText}`,
        );
      }

      assert.equal(sha256File(dbPath), beforeMailSha, "Gate D Rust smoke mutated mail.sqlite");
      assert.equal(sha256File(upgradeDbPath), beforeUpgradeSha, "Gate D Rust smoke mutated mail-body-upgrade.sqlite");
      assert.equal(sha256File(legacySecretPath), beforeLegacySecretSha, "Gate D Rust smoke mutated legacy DPAPI file");

      const verifyDb = new DatabaseSync(dbPath, { readOnly: true });
      try {
        assert.equal(verifyDb.prepare("PRAGMA integrity_check").get().integrity_check, "ok");
        assert.equal(verifyDb.prepare("SELECT COUNT(*) AS cnt FROM messages").get().cnt, result.totalMessagesAfterBulk);
        assert.equal(verifyDb.prepare("SELECT COUNT(*) AS cnt FROM messages WHERE id LIKE 'bulk-%'").get().cnt, result.bulkMessagesVerified);
        assert.equal(verifyDb.prepare("SELECT COUNT(*) AS cnt FROM message_fts5 WHERE message_fts5 MATCH 'gatebulk'").get().cnt, result.bulkMessagesVerified);
      } finally {
        verifyDb.close();
      }

      const persistedSettings = JSON.parse(fs.readFileSync(path.join(profileDir, "settings.json"), "utf8"));
      assert.equal(
        persistedSettings.brainCompose?.accounts?.["acc:gmail"]?.preferredFromAddress,
        "alias@example.invalid",
        "Rust settings normalization dropped acc:gmail preferredFromAddress",
      );
      assert.equal(
        persistedSettings.brainCompose?.accounts?.["acc:gmail"]?.aliases?.[0]?.address,
        "alias@example.invalid",
        "Rust settings normalization dropped acc:gmail alias",
      );
      const localFolder = JSON.parse(fs.readFileSync(path.join(profileDir, "mail", "local", "Receipts", "folder.json"), "utf8"));
      assert.equal(localFolder.name, "Receipts");

      rustLiveProfileSmoke = "passed (packaged morrow-desktop-macos --live-profile --smoke)";
      status = "pass";
    }

    return {
      gate: "D",
      status,
      platform: targetPlatform,
      totalMessages: result.totalMessages,
      bulkMessagesVerified: result.bulkMessagesVerified,
      totalMessagesAfterBulk: result.totalMessagesAfterBulk,
      replayedDrafts: result.replayedDrafts,
      scheduledRowsPreserved: result.scheduledRowsPreserved,
      integrity: result.integrity,
      legacyDpapiReadOnlyPreserved: result.legacyDpapiReadOnlyPreserved,
      rustLiveProfileSmoke,
    };
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
}

async function runGateE(opts) {
  const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8"));
  const scripts = pkg.scripts || {};
  const hasStartElectron =
    (typeof scripts.start === "string" && scripts.start.includes("electron")) ||
    (typeof scripts["start:electron"] === "string" && scripts["start:electron"].includes("electron"));
  const hasDistMacElectron =
    (typeof scripts["dist:mac"] === "string" && scripts["dist:mac"].includes("electron-builder")) ||
    (typeof scripts["dist:electron:mac"] === "string" && scripts["dist:electron:mac"].includes("electron-builder"));
  const hasDistWinElectron =
    (typeof scripts["dist:win"] === "string" && scripts["dist:win"].includes("electron-builder")) ||
    (typeof scripts["dist:electron:win"] === "string" && scripts["dist:electron:win"].includes("electron-builder"));
  assert.ok(hasStartElectron && hasDistMacElectron && hasDistWinElectron, "Electron fallback commands missing from package.json");

  if (opts.dryCheck) {
    return {
      gate: "E",
      status: "pass-dry",
      electronScriptsPreserved: true,
    };
  }

  // Cross-version downgrade check: open a Gate-D-upgraded profile with Electron-side SQLite & schema checks.
  const legacyBin = buildLegacyCutoverBinary();
  const profileDir = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-e-")));
  try {
    const gateDSeed = seedAndUpgradeSyntheticProfile(legacyBin, profileDir);
    const upgradedDb = new DatabaseSync(path.join(profileDir, "mail-body-upgrade.sqlite"));
    try {
      assert.equal(upgradedDb.prepare("PRAGMA integrity_check").get().integrity_check, "ok");
      const storage = upgradedDb.prepare("SELECT generation, sequence FROM morrow_storage WHERE id = 1").get();
      assert.equal(storage.sequence, 0);
      const msgs = upgradedDb.prepare("SELECT COUNT(*) AS cnt FROM messages").get();
      assert.equal(msgs.cnt, 3);
      const drafts = upgradedDb.prepare("SELECT COUNT(*) AS cnt FROM messages WHERE is_draft = 1").get();
      assert.equal(drafts.cnt, 2);
      const scheduled = upgradedDb.prepare("SELECT COUNT(*) AS cnt FROM scheduled_sends").get();
      assert.equal(scheduled.cnt, 2);
      // Verify Electron-side write compatibility after Rust upgrade does not fail or lock.
      upgradedDb.prepare("UPDATE morrow_storage SET sequence = 2 WHERE id = 1").run();
      assert.equal(upgradedDb.prepare("SELECT sequence FROM morrow_storage WHERE id = 1").get().sequence, 2);
    } finally {
      upgradedDb.close();
    }
    const liveDb = new DatabaseSync(path.join(profileDir, "mail.sqlite"), { readOnly: true });
    try {
      assert.equal(liveDb.prepare("PRAGMA integrity_check").get().integrity_check, "ok");
      assert.equal(liveDb.prepare("SELECT COUNT(*) AS cnt FROM messages").get().cnt, gateDSeed.totalMessagesAfterBulk);
    } finally {
      liveDb.close();
    }
    assert.ok(fs.existsSync(path.join(profileDir, "secrets", "morrow-mail_acc_gmail")));
    return {
      gate: "E",
      status: "pass",
      electronScriptsPreserved: true,
      upgradedProfileBackwardCompatible: true,
    };
  } finally {
    fs.rmSync(profileDir, { recursive: true, force: true });
  }
}

async function runGateF(opts, targetPlatform = resolveTargetPlatform(opts?.platform || "auto")) {
  // 1. Verify quiescence hold on unsaved compose draft -> resume once saved/closed.
  const gate = createGate();
  let releaseDraft;
  const draftHold = gate.run(() => new Promise((resolve) => { releaseDraft = resolve; }));
  assert.equal(gate.pending, 1);
  let drained = false;
  const prep = gate.prepare().then(() => { drained = true; });
  assert.throws(() => gate.run(() => {}), /preparing to restart/);
  assert.equal(drained, false);
  releaseDraft();
  await Promise.all([draftHold, prep]);
  assert.equal(drained, true);
  gate.resume();
  assert.equal(gate.run(() => "ready"), "ready");

  if (opts.dryCheck) {
    return {
      gate: "F",
      status: "pass-dry",
      quiescenceGateVerified: true,
    };
  }

  // 2. Run Rust updater-policy 3-stage fault-injection, interrupted download, and recovery-required tests.
  const updRes = runScript("Gate F (check-rust-updater-policy.cjs)", "scripts/check-rust-updater-policy.cjs");
  assert.ok(
    updRes.stdout.includes("Rust updater execution real-filesystem E2E passed")
      || updRes.stdout.includes("rust-updater-policy-ok"),
  );

  // 3. On darwin arm64, exercise journal rollback on the packed candidate Morrow Mail.app.
  let packedBundleRollback = "deferred (requires darwin arm64 packed bundle)";
  let status = "deferred";
  if (targetPlatform === "macos" && process.platform === "darwin" && process.arch === "arm64") {
    const packedDir = path.join(ROOT, "dist", "rust-candidate", "mac-arm64", "Morrow Mail.app");
    assert.ok(fs.existsSync(packedDir), `Missing packed macOS bundle at ${packedDir} (run Gate A first)`);
    const tmpRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-f-")));
    const profileDir = fs.realpathSync.native(fs.mkdtempSync(path.join(tmpRoot, "morrow-dev-profile-gatef-")));
    try {
      const dbPath = seedSyntheticLiveProfile(profileDir);
      const beforeMailSha = sha256File(dbPath);
      const { targetApp } = seedStartupRecoveryFixture(profileDir);
      const uri = mintSyntheticLiveLink(profileDir);
      const homeDir = path.join(tmpRoot, "home");
      fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
      const packedExe = path.join(packedDir, "Contents", "MacOS", "morrow-desktop-macos");
      const res = await launchBundledAppAndMeasure(
        packedExe,
        ["--live-profile", profileDir, "--smoke", uri],
        cleanHostEnv(homeDir, tmpRoot),
      );
      assert.ok(res.stderr.includes("Live cold-start URL and journal recovery passed"));
      assert.equal(fs.readFileSync(path.join(targetApp, "Contents", "marker.txt"), "utf8"), "restored-bundle");
      assert.equal(sha256File(dbPath), beforeMailSha, "Gate F rollback mutated synthetic mail.sqlite");
      packedBundleRollback = "verified-on-packed-app-bundle";
      status = "pass";
    } finally {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  }

  return {
    gate: "F",
    status,
    platform: targetPlatform,
    quiescenceGateVerified: true,
    updaterPolicyFaultSuite: "passed",
    packedBundleRollback,
  };
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const targetPlatform = resolveTargetPlatform(opts.platform);
  const hostPlatform = resolveHostPlatform();
  if (!opts.dryCheck && opts.platform !== "auto" && targetPlatform !== hostPlatform) {
    throw new Error(
      `Cross-platform --platform ${targetPlatform} without --dry-check cannot run native checks on host ${process.platform}/${process.arch}; pass --dry-check or run on ${targetPlatform}.`,
    );
  }
  const startedAt = new Date().toISOString();
  const revision = execFileSync("git", ["rev-parse", "HEAD"], { cwd: ROOT, encoding: "utf8" }).trim();

  const results = {};
  if (opts.gates.has("A")) results.A = await runGateA(targetPlatform, opts);
  if (opts.gates.has("B")) results.B = await runGateB(targetPlatform, opts);
  if (opts.gates.has("C")) results.C = await runGateC(targetPlatform, opts);
  if (opts.gates.has("D")) results.D = await runGateD(opts, targetPlatform);
  if (opts.gates.has("E")) results.E = await runGateE(opts);
  if (opts.gates.has("F")) results.F = await runGateF(opts, targetPlatform);

  const allPassed = Object.values(results).every((item) => item.status === "pass" || item.status === "pass-dry");
  const summary = {
    ok: allPassed,
    startedAt,
    completedAt: new Date().toISOString(),
    revision,
    hostPlatform: process.platform,
    hostArch: process.arch,
    targetPlatform,
    dryCheck: opts.dryCheck,
    gatesRequested: [...opts.gates],
    results,
  };

  const jsonText = JSON.stringify(summary, null, 2);
  if (opts.jsonOut) {
    fs.mkdirSync(path.dirname(opts.jsonOut), { recursive: true });
    fs.writeFileSync(opts.jsonOut, `${jsonText}\n`, "utf8");
  }
  console.log(jsonText);
  if (!allPassed) {
    process.exitCode = 1;
  }
}

if (require.main === module) {
  main().catch((error) => {
    console.error(error?.stack || error?.message || String(error));
    process.exitCode = 1;
  });
}

module.exports = {
  ALL_GATES,
  ELECTRON_BASELINE_RSS_MIB,
  parseArgs,
  runGateA,
  runGateB,
  runGateC,
  runGateD,
  runGateE,
  runGateF,
};
