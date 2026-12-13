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
const { createInterface } = require("node:readline");
const { DatabaseSync } = require("node:sqlite");
const { createLocalMessageLinks } = require("./fixtures/rust-parity/local-message-link");
const { createGate } = require("./fixtures/rust-parity/update-quiescence");
const { macZipName } = require("./lib/update-manifest");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const ROOT = path.resolve(__dirname, "..");
const ALL_GATES = ["A", "B", "C", "D", "E", "F"];
const ELECTRON_BASELINE_RSS_MIB = {
  macos: 553.75,
  windows: 423.22,
};
const ELECTRON_WINDOWS_MAIN_BASELINE_RSS_MIB = 128.76;
const WINDOWS_WEBVIEW2_SUMMED_WS_CEILING_MIB = 768.0;

function roundMiB(bytes) {
  return Math.round((bytes / (1024 * 1024)) * 100) / 100;
}
const WINDOWS_POWERSHELL = path.join(
  process.env.SystemRoot || "C:\\Windows",
  "System32",
  "WindowsPowerShell",
  "v1.0",
  "powershell.exe",
);
const WINDOWS_UNINSTALL_REG_KEY = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\MorrowMail";
const WINDOWS_PROTOCOL_REG_KEY = "HKCU\\Software\\Classes\\morrow-message";
const WINDOWS_PROTOCOL_CMD_REG_KEY = `${WINDOWS_PROTOCOL_REG_KEY}\\shell\\open\\command`;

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
      MORROW_MAIL_SECRETS: "memory",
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
    MORROW_MAIL_SECRETS: "memory",
  };
}

function assertCleanPathNoNodeOrElectron(env) {
  const probe = process.platform === "win32" ? "where.exe" : "which";
  for (const runtime of ["node", "electron"]) {
    const res = spawnSync(probe, [runtime], { env, encoding: "utf8", windowsHide: true });
    assert.notEqual(res.status, 0, `Clean-host PATH exposed ${runtime}: ${res.stdout}`);
  }
}

const SYNTHETIC_MSG1_SUBJECT = "Quarterly Invoice — 東京 🌱";
const SYNTHETIC_MSG1_BODY = "Please review invoice #42.\nSecond line.";
const SYNTHETIC_MSG1_RFC_ID = "<m1@example.invalid>";

function minimalZipBytes() {
  const name = Buffer.from("hello.txt", "utf8");
  const local = Buffer.alloc(30 + name.length);
  local.writeUInt32LE(0x04034b50, 0);
  local.writeUInt16LE(20, 4);
  local.writeUInt16LE(0x0800, 6);
  local.writeUInt16LE(name.length, 26);
  name.copy(local, 30);

  const cd = Buffer.alloc(46 + name.length);
  cd.writeUInt32LE(0x02014b50, 0);
  cd.writeUInt16LE(20, 4);
  cd.writeUInt16LE(20, 6);
  cd.writeUInt16LE(0x0800, 8);
  cd.writeUInt32LE(5, 24);
  cd.writeUInt16LE(name.length, 28);
  name.copy(cd, 46);

  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(1, 8);
  eocd.writeUInt16LE(1, 10);
  eocd.writeUInt32LE(cd.length, 12);
  eocd.writeUInt32LE(local.length, 16);
  return Buffer.concat([local, cd, eocd]);
}

function seedWindowsLiveExtras(profileDir, { includeSecondAccount = false, includeMessages = false } = {}) {
  const dbPath = path.join(profileDir, "mail.sqlite");
  const db = new DatabaseSync(dbPath);
  const msg2Attachments = [
    { id: "att-txt", filename: "notes.txt", size: 11, contentType: "text/plain" },
    { id: "att-bat", filename: "script.bat", size: 9, contentType: "application/x-bat" },
    { id: "att-lnk", filename: "shortcut.lnk", size: 9, contentType: "application/octet-stream" },
  ];
  const msg2ListUnsubscribe = JSON.stringify({
    urls: [
      "https://unsubscribe.example.invalid/optout",
      "mailto:leave@example.invalid?subject=Bye",
    ],
    oneClick: true,
  });
  try {
    db.exec(`
      CREATE TABLE IF NOT EXISTS zip_attachments (account_id TEXT, email_id TEXT, attachment_id TEXT, filename TEXT, data BLOB);
    `);
    const extraZipRows = [
      ["msg-1", "att-zip", "bundle.zip", minimalZipBytes()],
      ["msg-2", "att-txt", "notes.txt", Buffer.from("hello notes", "utf8")],
      ["msg-2", "att-bat", "script.bat", Buffer.from("@echo off", "utf8")],
      ["msg-2", "att-lnk", "shortcut.lnk", Buffer.from("fake-lnk!", "utf8")],
    ];
    const hasZipRow = db.prepare(
      "SELECT COUNT(*) AS cnt FROM zip_attachments WHERE account_id = 'syn-live' AND email_id = ? AND attachment_id = ?",
    );
    const insertZipRow = db.prepare("INSERT INTO zip_attachments VALUES ('syn-live', ?, ?, ?, ?)");
    for (const [emailId, attachmentId, filename, data] of extraZipRows) {
      if (hasZipRow.get(emailId, attachmentId).cnt === 0) {
        insertZipRow.run(emailId, attachmentId, filename, data);
      }
    }
    const messageColumns = db.prepare("PRAGMA table_info(messages)").all();
    if (!messageColumns.some((col) => col.name === "list_unsubscribe_json")) {
      db.exec("ALTER TABLE messages ADD COLUMN list_unsubscribe_json TEXT");
    }
    if (includeSecondAccount) {
      db.exec(`
        INSERT OR IGNORE INTO accounts VALUES ('syn-other', 'other@example.invalid', 'Other Account', 'custom');
        INSERT OR IGNORE INTO folders VALUES ('syn-live', 'Archive', 'Archive', 'archive');
        INSERT OR IGNORE INTO folders VALUES ('syn-other', 'INBOX', 'Inbox', 'inbox');
      `);
    }
    if (includeMessages) {
      db.exec(`
        INSERT OR IGNORE INTO messages (
          id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
          date_iso, date_source, list_sort_ts, unread, has_body, body_complete, body_warning,
          thread_id, snippet, text_body, html_body, to_json, cc_json, bcc_json, attachments_json,
          is_draft, draft_pending, rfc_message_id, in_reply_to, list_unsubscribe_json
        ) VALUES (
          'msg-2', 'syn-live', 'Archive', 'Followup Notes 東京',
          'bob@example.invalid', 'bob@example.invalid', 'Bob',
          '2026-08-05T12:00:00Z', 'header', 1785931200000, 0, 1, 1, '',
          'thr-live', 'Archived body', 'Archived item body.', NULL,
          '["someone-else@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m2@example.invalid>', NULL, NULL
        ), (
          'msg-3', 'syn-live', 'INBOX', 'Incomplete Message',
          'carol@example.invalid', 'carol@example.invalid', 'Carol',
          '2026-07-15T09:00:00Z', 'header', 1784106000000, 1, 0, 0, '',
          NULL, '', '', NULL,
          '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '<m3@example.invalid>', NULL, NULL
        );
        INSERT OR IGNORE INTO message_fts VALUES
          ('quarterly', 'msg-1', 'subject'),
          ('invoice', 'msg-1', 'subject'),
          ('東京', 'msg-1', 'subject'),
          ('東京', 'msg-2', 'subject'),
          ('followup', 'msg-2', 'subject');
      `);
    }
    const msg2Row = db.prepare("SELECT attachments_json FROM messages WHERE id = 'msg-2'").get();
    if (msg2Row) {
      let existingAttachments = [];
      try {
        const parsed = JSON.parse(msg2Row.attachments_json || "[]");
        if (Array.isArray(parsed)) existingAttachments = parsed;
      } catch {
        existingAttachments = [];
      }
      const existingIds = new Set(existingAttachments.map((item) => item && item.id));
      const mergedAttachments = [
        ...existingAttachments,
        ...msg2Attachments.filter((att) => !existingIds.has(att.id)),
      ];
      db.prepare("UPDATE messages SET attachments_json = ?, list_unsubscribe_json = ? WHERE id = 'msg-2'")
        .run(JSON.stringify(mergedAttachments), msg2ListUnsubscribe);
    }
  } finally {
    db.close();
  }

  const tplDbPath = path.join(profileDir, "templates.sqlite");
  if (!fs.existsSync(tplDbPath)) {
    const tdb = new DatabaseSync(tplDbPath);
    try {
      tdb.exec(`
        CREATE TABLE accounts (id TEXT PRIMARY KEY);
        INSERT INTO accounts VALUES ('syn-live');
        CREATE TABLE mail_templates (id TEXT PRIMARY KEY, account_id TEXT, name TEXT, subject TEXT, html_body TEXT);
        INSERT INTO mail_templates VALUES ('tpl-1', 'syn-live', 'Greeting', 'Hello', '<p>Hi</p>');
      `);
    } finally {
      tdb.close();
    }
  }

  const settingsPath = path.join(profileDir, "settings.json");
  if (!fs.existsSync(settingsPath)) {
    fs.writeFileSync(
      settingsPath,
      JSON.stringify({ theme: "light", accent: "#193C34", timeFormat: "24h" }),
      { mode: 0o600 },
    );
  }
}

function seedSyntheticLiveProfile(profileDir, targetPlatform = resolveHostPlatform()) {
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
        is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT,
        list_unsubscribe_json TEXT
      );
      CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
      INSERT INTO messages VALUES (
        'msg-1', 'syn-live', 'INBOX', '${SYNTHETIC_MSG1_SUBJECT}',
        'alice@example.invalid', 'alice@example.invalid', 'Alice',
        '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
        'thr-live', 'Invoice attached', 'Please review invoice #42.\nSecond line.', NULL,
        '["owner@example.invalid"]', '[]', '[]', '[]', 0, 0, '${SYNTHETIC_MSG1_RFC_ID}', NULL, NULL
      );
      INSERT INTO message_fts VALUES ('synthetic', 'msg-1', 'subject');
    `);
  } finally {
    db.close();
  }
  if (targetPlatform === "windows") {
    seedWindowsLiveExtras(profileDir, { includeSecondAccount: true, includeMessages: true });
  }
  return dbPath;
}

function seedStartupRecoveryFixture(profileDir, targetPlatform = resolveHostPlatform()) {
  const canonProfile = fs.realpathSync.native(profileDir);
  const staging = path.join(canonProfile, ".morrow-update-v9.9.9");
  const isWindows = targetPlatform === "windows";
  const targetApp = path.join(canonProfile, isWindows ? "app-target" : "Morrow Mail.app");
  const markerRel = isWindows ? "sentinel.txt" : path.join("Contents", "marker.txt");
  const backupMarkerPath = path.join(staging, "previous.app", markerRel);
  fs.mkdirSync(path.dirname(backupMarkerPath), { recursive: true, mode: 0o700 });
  fs.writeFileSync(backupMarkerPath, "restored-bundle");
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
  return { staging, targetApp, markerRel };
}

function mintSyntheticLiveLink(profileDir) {
  const proof = crypto
    .createHash("sha256")
    .update(
      JSON.stringify([
        "syn-live",
        "msg-1",
        "INBOX",
        SYNTHETIC_MSG1_RFC_ID,
        SYNTHETIC_MSG1_SUBJECT,
        SYNTHETIC_MSG1_BODY,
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

function computeDpapiV2Filename(service, account) {
  const hasher = crypto.createHash("sha256");
  const svcBuf = Buffer.from(service, "utf8");
  const accBuf = Buffer.from(account, "utf8");
  const svcLen = Buffer.alloc(8);
  const accLen = Buffer.alloc(8);
  svcLen.writeBigUInt64LE(BigInt(svcBuf.length));
  accLen.writeBigUInt64LE(BigInt(accBuf.length));
  hasher.update(Buffer.from("morrow-secrets-store:dpapi-v2\0", "utf8"));
  hasher.update(svcLen);
  hasher.update(svcBuf);
  hasher.update(accLen);
  hasher.update(accBuf);
  return `v2-${hasher.digest("hex")}.dpapi`;
}

function queryRegistryValue(regKey, valueName) {
  const args = valueName ? ["query", regKey, "/v", valueName] : ["query", regKey, "/ve"];
  const res = spawnSync("reg.exe", args, { encoding: "utf8", windowsHide: true, timeout: 10_000 });
  if (res.status !== 0) return null;
  const line = res.stdout.split(/\r?\n/).find((row) => /\bREG_(?:SZ|EXPAND_SZ)\b/.test(row));
  if (!line) return null;
  const match = line.match(/\bREG_(?:SZ|EXPAND_SZ)\s+(.*)$/);
  return match ? match[1].trim() : null;
}

function writeRegistryDefault(regKey, value) {
  execFileSync("reg.exe", ["add", regKey, "/ve", "/t", "REG_SZ", "/d", value, "/f"], {
    windowsHide: true,
    stdio: "ignore",
    timeout: 10_000,
  });
}

function deleteRegistryKey(regKey) {
  spawnSync("reg.exe", ["delete", regKey, "/f"], {
    windowsHide: true,
    stdio: "ignore",
    timeout: 10_000,
  });
}

function queryUninstallInstallLocation() {
  return queryRegistryValue(WINDOWS_UNINSTALL_REG_KEY, "InstallLocation");
}

function resolveInstalledWindowsApp() {
  const { INSTALLED_LAUNCHER } = require("./pack-native-windows");
  const installDir = queryUninstallInstallLocation();
  assert.ok(installDir, "Missing Windows Uninstall registry InstallLocation (run Gate A first)");
  const appExe = path.join(installDir, INSTALLED_LAUNCHER);
  const mcpExe = path.join(installDir, "morrow-mcp-native.exe");
  const uninstallerExe = path.join(installDir, "Uninstall.exe");
  assert.ok(fs.existsSync(appExe), `Missing installed Windows launcher at ${appExe}`);
  assert.ok(fs.existsSync(mcpExe), `Missing installed Windows morrow-mcp-native at ${mcpExe}`);
  return { installDir, appExe, mcpExe, uninstallerExe };
}

async function waitForAuUninstallerExit(uninstTmp, timeoutMs = 30_000) {
  const normPrefix = path.resolve(uninstTmp).toLowerCase();
  const escaped = normPrefix.replace(/'/g, "''");
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const res = spawnSync(
      WINDOWS_POWERSHELL,
      [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        `@(Get-CimInstance Win32_Process -Filter "Name='Au_.exe'" | Where-Object { $_.ExecutablePath -and $_.ExecutablePath.ToLower().StartsWith('${escaped}') }).Count`,
      ],
      { encoding: "utf8", windowsHide: true, timeout: 10_000 },
    );
    if (res.status === 0 && Number((res.stdout || "").trim()) === 0) {
      await new Promise((r) => setTimeout(r, 250));
      return;
    }
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error(`Timed out waiting for NSIS uninstaller Au_.exe under ${uninstTmp} to exit`);
}

async function runNsisUninstallerAndWait(uninstallerPath, baseEnv) {
  const uninstTmp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-uninst-tmp-"));
  try {
    const env = { ...baseEnv, TEMP: uninstTmp, TMP: uninstTmp, TMPDIR: uninstTmp };
    const res = spawnSync(uninstallerPath, ["/S"], {
      cwd: path.dirname(uninstallerPath),
      env,
      encoding: "utf8",
      windowsHide: true,
      timeout: 30_000,
    });
    assert.ifError(res.error);
    await waitForAuUninstallerExit(uninstTmp);
    return res;
  } finally {
    fs.rmSync(uninstTmp, { recursive: true, force: true, maxRetries: 5 });
  }
}

async function launchWindowsAppInJob(appExe, args, env, timeoutMs = 45_000) {
  const launchScratch = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-win-launch-")));
  const stdoutPath = path.join(launchScratch, "stdout.log");
  const stderrPath = path.join(launchScratch, "stderr.log");
  const start = performance.now();

  const script = `
$ErrorActionPreference = 'Stop'
$code = @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Web.Script.Serialization;

namespace MorrowWinGate {
  [StructLayout(LayoutKind.Sequential)]
  public struct SECURITY_ATTRIBUTES {
    public int nLength;
    public IntPtr lpSecurityDescriptor;
    public int bInheritHandle;
  }

  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  public struct STARTUPINFOW {
    public int cb;
    public string lpReserved;
    public string lpDesktop;
    public string lpTitle;
    public int dwX;
    public int dwY;
    public int dwXSize;
    public int dwYSize;
    public int dwXCountChars;
    public int dwYCountChars;
    public int dwFillAttribute;
    public int dwFlags;
    public short wShowWindow;
    public short cbReserved2;
    public IntPtr lpReserved2;
    public IntPtr hStdInput;
    public IntPtr hStdOutput;
    public IntPtr hStdError;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct PROCESS_INFORMATION {
    public IntPtr hProcess;
    public IntPtr hThread;
    public int dwProcessId;
    public int dwThreadId;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
    public long PerProcessUserTimeLimit;
    public long PerJobUserTimeLimit;
    public uint LimitFlags;
    public UIntPtr MinimumWorkingSetSize;
    public UIntPtr MaximumWorkingSetSize;
    public uint ActiveProcessLimit;
    public UIntPtr Affinity;
    public uint PriorityClass;
    public uint SchedulingClass;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct IO_COUNTERS {
    public ulong ReadOperationCount;
    public ulong WriteOperationCount;
    public ulong OtherOperationCount;
    public ulong ReadTransferCount;
    public ulong WriteTransferCount;
    public ulong OtherTransferCount;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
    public JOBOBJECT_BASIC_LIMIT_INFORMATION BasicLimitInformation;
    public IO_COUNTERS IoInfo;
    public UIntPtr ProcessMemoryLimit;
    public UIntPtr JobMemoryLimit;
    public UIntPtr PeakProcessMemoryUsed;
    public UIntPtr PeakJobMemoryUsed;
  }

  [StructLayout(LayoutKind.Sequential)]
  public struct PROCESS_MEMORY_COUNTERS_EX {
    public uint cb;
    public uint PageFaultCount;
    public UIntPtr PeakWorkingSetSize;
    public UIntPtr WorkingSetSize;
    public UIntPtr QuotaPeakPagedPoolUsage;
    public UIntPtr QuotaPagedPoolUsage;
    public UIntPtr QuotaPeakNonPagedPoolUsage;
    public UIntPtr QuotaNonPagedPoolUsage;
    public UIntPtr PagefileUsage;
    public UIntPtr PeakPagefileUsage;
    public UIntPtr PrivateUsage;
  }

  public static class JobLauncher {
    static readonly IntPtr INVALID_HANDLE = new IntPtr(-1);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateFileW(
      string lpFileName, uint dwDesiredAccess, uint dwShareMode,
      ref SECURITY_ATTRIBUTES lpSecurityAttributes, uint dwCreationDisposition,
      uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool CreateProcessW(
      string lpApplicationName, StringBuilder lpCommandLine,
      IntPtr lpProcessAttributes, IntPtr lpThreadAttributes,
      bool bInheritHandles, uint dwCreationFlags,
      IntPtr lpEnvironment, string lpCurrentDirectory,
      ref STARTUPINFOW lpStartupInfo, out PROCESS_INFORMATION lpProcessInformation);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern uint ResumeThread(IntPtr hThread);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool GetExitCodeProcess(IntPtr hProcess, out int lpExitCode);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObjectW(IntPtr lpJobAttributes, string lpName);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool AssignProcessToJobObject(IntPtr hJob, IntPtr hProcess);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool TerminateJobObject(IntPtr hJob, uint uExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool QueryInformationJobObject(
      IntPtr hJob, int JobObjectInfoClass, IntPtr lpJobObjectInfo,
      uint cbJobObjectInfoLength, out uint lpReturnLength);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern IntPtr OpenProcess(uint dwDesiredAccess, bool bInheritHandle, int dwProcessId);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool K32GetProcessMemoryInfo(IntPtr hProcess, out PROCESS_MEMORY_COUNTERS_EX ppsmemCounters, uint cb);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool QueryFullProcessImageNameW(IntPtr hProcess, uint dwFlags, StringBuilder lpExeName, ref uint lpdwSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CloseHandle(IntPtr hObject);

    static bool IsValidHandle(IntPtr h) {
      return h != IntPtr.Zero && h != INVALID_HANDLE;
    }

    static string QuoteArg(string arg) {
      if (arg == null) return "\\"\\"";
      if (arg.Length > 0 && arg.IndexOfAny(new[] { ' ', '\\t', '\\n', '\\v', '"' }) == -1) return arg;
      var sb = new StringBuilder();
      sb.Append('"');
      for (int i = 0; ; i++) {
        int backslashes = 0;
        while (i < arg.Length && arg[i] == '\\\\') { i++; backslashes++; }
        if (i == arg.Length) {
          sb.Append('\\\\', backslashes * 2);
          break;
        }
        if (arg[i] == '"') {
          sb.Append('\\\\', backslashes * 2 + 1);
          sb.Append('"');
        } else {
          sb.Append('\\\\', backslashes);
          sb.Append(arg[i]);
        }
      }
      sb.Append('"');
      return sb.ToString();
    }

    static IntPtr BuildEnvBlock(Dictionary<string, object> envDict) {
      if (envDict == null) return IntPtr.Zero;
      var sorted = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
      foreach (var kv in envDict) sorted[kv.Key] = Convert.ToString(kv.Value) ?? "";
      var sb = new StringBuilder();
      foreach (var kv in sorted) {
        sb.Append(kv.Key).Append('=').Append(kv.Value).Append('\\0');
      }
      if (sb.Length == 0) sb.Append('\\0');
      sb.Append('\\0');
      byte[] bytes = Encoding.Unicode.GetBytes(sb.ToString());
      IntPtr ptr = Marshal.AllocHGlobal(bytes.Length);
      Marshal.Copy(bytes, 0, ptr, bytes.Length);
      return ptr;
    }

    static void ReadProcessMemory(IntPtr hProcess, bool peak, out ulong wsBytes, out ulong privateBytes) {
      PROCESS_MEMORY_COUNTERS_EX pmc;
      uint cb = (uint)Marshal.SizeOf(typeof(PROCESS_MEMORY_COUNTERS_EX));
      pmc.cb = cb;
      if (!K32GetProcessMemoryInfo(hProcess, out pmc, cb)) {
        wsBytes = 0;
        privateBytes = 0;
        return;
      }
      wsBytes = peak ? pmc.PeakWorkingSetSize.ToUInt64() : pmc.WorkingSetSize.ToUInt64();
      privateBytes = pmc.PrivateUsage.ToUInt64();
    }

    static string ReadProcessName(IntPtr hProcess) {
      var sb = new StringBuilder(1024);
      uint sz = (uint)sb.Capacity;
      if (QueryFullProcessImageNameW(hProcess, 0u, sb, ref sz) && sz > 0) {
        return Path.GetFileName(sb.ToString(0, (int)sz));
      }
      return "unknown";
    }

    static ulong SampleJobProcesses(
      IntPtr hJob, IntPtr pidBuf, int bufBytes,
      HashSet<int> seenPids, out List<Dictionary<string, object>> snapshot
    ) {
      snapshot = new List<Dictionary<string, object>>();
      uint returned;
      if (!QueryInformationJobObject(hJob, 3, pidBuf, (uint)bufBytes, out returned)) return 0;
      int count = Marshal.ReadInt32(pidBuf, 4);
      ulong sum = 0;
      for (int i = 0; i < count; i++) {
        int pid = Marshal.ReadIntPtr(pidBuf, 8 + i * IntPtr.Size).ToInt32();
        seenPids.Add(pid);
        IntPtr hProc = OpenProcess(0x1000u, false, pid);
        if (hProc == IntPtr.Zero) continue;
        try {
          ulong wsBytes;
          ulong privBytes;
          ReadProcessMemory(hProc, false, out wsBytes, out privBytes);
          sum += wsBytes;
          snapshot.Add(new Dictionary<string, object> {
            { "pid", pid },
            { "name", ReadProcessName(hProc) },
            { "workingSetBytes", wsBytes },
            { "privateBytes", privBytes },
          });
        } finally {
          CloseHandle(hProc);
        }
      }
      return sum;
    }

    public static void Run(string payloadJson) {
      var json = new JavaScriptSerializer();
      json.MaxJsonLength = 16 * 1024 * 1024;
      var req = json.Deserialize<Dictionary<string, object>>(payloadJson);
      string command = (string)req["command"];
      var rawArgs = (System.Collections.ArrayList)req["args"];
      var cmdLine = new StringBuilder(QuoteArg(command));
      foreach (object item in rawArgs) cmdLine.Append(' ').Append(QuoteArg(Convert.ToString(item)));
      string cwd = (string)req["cwd"];
      string stdoutPath = (string)req["stdoutPath"];
      string stderrPath = (string)req["stderrPath"];
      int timeoutMs = Convert.ToInt32(req["timeoutMs"]);
      var envDict = (Dictionary<string, object>)req["env"];

      IntPtr pidBuf = Marshal.AllocHGlobal(8192);
      var sa = new SECURITY_ATTRIBUTES {
        nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES)),
        lpSecurityDescriptor = IntPtr.Zero,
        bInheritHandle = 1,
      };
      IntPtr hIn = INVALID_HANDLE, hOut = INVALID_HANDLE, hErr = INVALID_HANDLE;
      IntPtr envPtr = IntPtr.Zero;
      IntPtr hJob = CreateJobObjectW(IntPtr.Zero, null);
      if (hJob == IntPtr.Zero) throw new Exception("CreateJobObjectW failed: " + Marshal.GetLastWin32Error());
      var pi = new PROCESS_INFORMATION();
      try {
        hIn = CreateFileW("NUL", 0x80000000u, 7u, ref sa, 3u, 0u, IntPtr.Zero);
        if (!IsValidHandle(hIn)) throw new Exception("CreateFileW stdin failed: " + Marshal.GetLastWin32Error());
        hOut = CreateFileW(stdoutPath, 0x40000000u, 7u, ref sa, 2u, 0x80u, IntPtr.Zero);
        if (!IsValidHandle(hOut)) throw new Exception("CreateFileW stdout failed: " + Marshal.GetLastWin32Error());
        hErr = CreateFileW(stderrPath, 0x40000000u, 7u, ref sa, 2u, 0x80u, IntPtr.Zero);
        if (!IsValidHandle(hErr)) throw new Exception("CreateFileW stderr failed: " + Marshal.GetLastWin32Error());

        var si = new STARTUPINFOW {
          cb = Marshal.SizeOf(typeof(STARTUPINFOW)),
          dwFlags = 0x00000100,
          hStdInput = hIn,
          hStdOutput = hOut,
          hStdError = hErr,
        };
        envPtr = BuildEnvBlock(envDict);
        uint flags = 0x00000004u | 0x00000400u | 0x08000000u;
        var sw = Stopwatch.StartNew();
        if (!CreateProcessW(null, cmdLine, IntPtr.Zero, IntPtr.Zero, true, flags, envPtr, cwd, ref si, out pi)) {
          throw new Exception("CreateProcessW failed: " + Marshal.GetLastWin32Error());
        }
        CloseHandle(hIn); hIn = INVALID_HANDLE;
        CloseHandle(hOut); hOut = INVALID_HANDLE;
        CloseHandle(hErr); hErr = INVALID_HANDLE;

        if (!AssignProcessToJobObject(hJob, pi.hProcess)) {
          int err = Marshal.GetLastWin32Error();
          TerminateProcess(pi.hProcess, 1u);
          throw new Exception("AssignProcessToJobObject failed: " + err);
        }
        if (ResumeThread(pi.hThread) == 0xFFFFFFFFu) {
          int err = Marshal.GetLastWin32Error();
          TerminateJobObject(hJob, 1u);
          throw new Exception("ResumeThread failed: " + err);
        }
        CloseHandle(pi.hThread); pi.hThread = IntPtr.Zero;

        var seenPids = new HashSet<int>();
        seenPids.Add(pi.dwProcessId);
        ulong sampledPeakTreeWs = 0;
        var peakProcesses = new List<Dictionary<string, object>>();
        bool timedOut = false;

        while (WaitForSingleObject(pi.hProcess, 25u) == 0x00000102u) {
          List<Dictionary<string, object>> snap;
          ulong treeWs = SampleJobProcesses(hJob, pidBuf, 8192, seenPids, out snap);
          if (treeWs > sampledPeakTreeWs) {
            sampledPeakTreeWs = treeWs;
            peakProcesses = snap;
          }
          if (sw.ElapsedMilliseconds > timeoutMs) {
            timedOut = true;
            TerminateJobObject(hJob, 1u);
            break;
          }
        }
        sw.Stop();
        if (timedOut) {
          throw new Exception("Process timed out after " + timeoutMs + "ms");
        }

        int exitCode = -1;
        GetExitCodeProcess(pi.hProcess, out exitCode);
        ulong mainPeakRssBytes;
        ulong mainPrivateBytes;
        ReadProcessMemory(pi.hProcess, true, out mainPeakRssBytes, out mainPrivateBytes);
        if (peakProcesses.Count == 0) {
          peakProcesses.Add(new Dictionary<string, object> {
            { "pid", pi.dwProcessId },
            { "name", Path.GetFileName(command) },
            { "workingSetBytes", mainPeakRssBytes },
            { "privateBytes", mainPrivateBytes },
          });
        }

        ulong peakJobCommitBytes = 0;
        int extSize = Marshal.SizeOf(typeof(JOBOBJECT_EXTENDED_LIMIT_INFORMATION));
        IntPtr extBuf = Marshal.AllocHGlobal(extSize);
        try {
          uint retLen;
          if (QueryInformationJobObject(hJob, 9, extBuf, (uint)extSize, out retLen)) {
            var info = (JOBOBJECT_EXTENDED_LIMIT_INFORMATION)Marshal.PtrToStructure(
              extBuf, typeof(JOBOBJECT_EXTENDED_LIMIT_INFORMATION));
            peakJobCommitBytes = info.PeakJobMemoryUsed.ToUInt64();
          }
        } finally {
          Marshal.FreeHGlobal(extBuf);
        }

        ulong summedWorkingSetBytes = Math.Max(mainPeakRssBytes, sampledPeakTreeWs);
        var pidsList = new List<int>(seenPids);
        Console.Out.WriteLine(json.Serialize(new Dictionary<string, object> {
          { "status", exitCode },
          { "elapsedMs", Math.Round(sw.Elapsed.TotalMilliseconds * 100.0) / 100.0 },
          { "mainPeakRssBytes", mainPeakRssBytes },
          { "peakJobCommitBytes", peakJobCommitBytes },
          { "summedWorkingSetBytes", summedWorkingSetBytes },
          { "treePids", pidsList },
          { "peakProcesses", peakProcesses },
        }));
        Console.Out.Flush();
      } finally {
        Marshal.FreeHGlobal(pidBuf);
        if (IsValidHandle(hIn)) CloseHandle(hIn);
        if (IsValidHandle(hOut)) CloseHandle(hOut);
        if (IsValidHandle(hErr)) CloseHandle(hErr);
        if (pi.hThread != IntPtr.Zero) CloseHandle(pi.hThread);
        if (pi.hProcess != IntPtr.Zero) CloseHandle(pi.hProcess);
        if (envPtr != IntPtr.Zero) Marshal.FreeHGlobal(envPtr);
        CloseHandle(hJob);
      }
    }
  }
}
'@
Add-Type -TypeDefinition $code -ReferencedAssemblies System.Web.Extensions
$payload = [Console]::In.ReadToEnd()
[MorrowWinGate.JobLauncher]::Run($payload)
`;
  const scriptPath = path.join(launchScratch, "job-launcher.ps1");
  const payload = JSON.stringify({
    command: appExe,
    args,
    cwd: ROOT,
    stdoutPath,
    stderrPath,
    timeoutMs,
    env,
  });

  try {
    fs.writeFileSync(scriptPath, script, "utf8");
    const ps = spawn(
      WINDOWS_POWERSHELL,
      ["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", scriptPath],
      { cwd: ROOT, windowsHide: true, stdio: ["pipe", "pipe", "pipe"] },
    );
    let psStdout = "";
    let psStderr = "";
    ps.stdout.setEncoding("utf8").on("data", (chunk) => { psStdout += chunk; });
    ps.stderr.setEncoding("utf8").on("data", (chunk) => { psStderr += chunk; });
    ps.stdin.write(payload);
    ps.stdin.end();

    const closed = once(ps, "close");
    const killer = setTimeout(() => {
      try { ps.kill("SIGKILL"); } catch {}
    }, timeoutMs + 15_000);
    let psCode;
    let psSignal;
    try {
      [psCode, psSignal] = await closed;
    } finally {
      clearTimeout(killer);
    }
    const elapsedMs = Math.round((performance.now() - start) * 100) / 100;
    assert.equal(psSignal, null, `Windows Job launcher terminated by signal ${psSignal}: ${psStderr}`);
    assert.equal(psCode, 0, `Windows Job launcher failed (${psCode}): ${psStderr}`);

    const jsonLine = psStdout
      .split(/\r?\n/)
      .map((row) => row.trim())
      .find((row) => row.startsWith("{"));
    assert.ok(jsonLine, `Missing JSON telemetry from Windows Job launcher: ${psStdout}`);
    const data = JSON.parse(jsonLine);

    const surviving = await waitForProcessTreeExit(data.treePids || [], 5_000);
    const stdout = fs.existsSync(stdoutPath) ? fs.readFileSync(stdoutPath, "utf8") : "";
    const stderr = fs.existsSync(stderrPath) ? fs.readFileSync(stderrPath, "utf8") : "";

    assert.equal(data.status, 0, `App exited with status ${data.status}: ${stderr}`);
    assert.equal(surviving.length, 0, `Orphan process remained after exit: pid=${surviving.join(",")}`);

    const peakJobCommitBytes = Number(data.peakJobCommitBytes) || 0;
    const mainPeakRssBytes = Number(data.mainPeakRssBytes) || 0;
    const summedWorkingSetBytes = Number(data.summedWorkingSetBytes) || 0;

    return {
      elapsedMs: Number(data.elapsedMs) || elapsedMs,
      peakRssBytes: peakJobCommitBytes,
      peakRssMiB: roundMiB(peakJobCommitBytes),
      peakJobCommitBytes,
      peakJobCommitMiB: roundMiB(peakJobCommitBytes),
      mainPeakRssBytes,
      mainPeakRssMiB: roundMiB(mainPeakRssBytes),
      summedWorkingSetBytes,
      summedWorkingSetMiB: roundMiB(summedWorkingSetBytes),
      peakProcesses: Array.isArray(data.peakProcesses) ? data.peakProcesses : [],
      stdout,
      stderr,
    };
  } finally {
    fs.rmSync(launchScratch, { recursive: true, force: true, maxRetries: 5 });
  }
}

async function waitForProcessTreeExit(pids, timeoutMs = 3_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const alive = pids.filter((pid) => {
      try {
        process.kill(pid, 0);
        return true;
      } catch {
        return false;
      }
    });
    if (alive.length === 0) return [];
    await new Promise((r) => setTimeout(r, 100));
  }
  return pids.filter((pid) => {
    try {
      process.kill(pid, 0);
      return true;
    } catch {
      return false;
    }
  });
}

async function launchBundledAppAndMeasure(appExe, args, env) {
  if (process.platform === "win32") {
    return launchWindowsAppInJob(appExe, args, env);
  }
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
  let treePids = child.pid ? [child.pid] : [];

  child.stdout.on("data", (chunk) => {
    stdout += chunk.toString("utf8");
  });
  child.stderr.on("data", (chunk) => {
    stderr += chunk.toString("utf8");
  });

  const sampler = process.platform === "darwin"
    ? setInterval(() => {
      if (child.pid) {
        const sample = readProcessTreeRssBytesMac(child.pid);
        if (sample.totalBytes > peakRssBytes) {
          peakRssBytes = sample.totalBytes;
        }
        for (const p of sample.treePids) {
          if (!treePids.includes(p)) treePids.push(p);
        }
      }
    }, 40)
    : null;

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
    const surviving = await waitForProcessTreeExit(treePids);
    assert.equal(surviving.length, 0, `Orphan process remained after exit: pid=${surviving.join(",")}`);

    return {
      elapsedMs,
      peakRssBytes,
      peakRssMiB: roundMiB(peakRssBytes),
      stdout,
      stderr,
    };
  } finally {
    if (sampler) clearInterval(sampler);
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
    const {
      INSTALLED_LAUNCHER,
      PRODUCT_NAME,
      SETUP_NAME,
      WINDOWS_CRATES,
      WIN_TARGET,
      packNativeWindows,
    } = require("./pack-native-windows");
    const {
      assertLicensesComplete,
      assertZeroNodeOrElectron,
      verifyBlockmapAndFeed,
    } = require("./check-rust-native-installers.cjs");
    const { verifyWindowsIcon } = require("./windows-icon");

    const preExistingInstall = queryUninstallInstallLocation();
    assert.equal(
      preExistingInstall,
      null,
      `Refusing to overwrite pre-existing Morrow Mail Windows installation at ${preExistingInstall}`,
    );

    const winPacked = await packNativeWindows({ outDir, version: pkg.version });
    assert.ok(fs.existsSync(winPacked.portablePath), `Missing portable Windows executable: ${winPacked.portablePath}`);
    const feedCheck = verifyBlockmapAndFeed({
      artifactPath: winPacked.setupPath,
      blockmapPath: winPacked.blockmapPath,
      feedPath: winPacked.feedPath,
      version: pkg.version,
      primaryName: SETUP_NAME,
    });

    const installRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-a-win-inst-")));
    const scratchRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-a-win-scratch-")));
    try {
      const isoHome = path.join(installRoot, "home");
      const isoLocal = path.join(installRoot, "localappdata");
      const isoAppData = path.join(installRoot, "appdata");
      fs.mkdirSync(isoHome, { recursive: true });
      fs.mkdirSync(isoLocal, { recursive: true });
      fs.mkdirSync(isoAppData, { recursive: true });
      const isoEnv = {
        ...process.env,
        HOME: isoHome,
        USERPROFILE: isoHome,
        LOCALAPPDATA: isoLocal,
        APPDATA: isoAppData,
        TMPDIR: scratchRoot,
        TMP: scratchRoot,
        TEMP: scratchRoot,
      };

      // 1. Missing WebView2 simulation must exit 2 before touching disk or registry.
      const simMissing = spawnSync(winPacked.setupPath, ["/S"], {
        env: { ...isoEnv, MORROW_SIMULATE_MISSING_WEBVIEW2: "1" },
        encoding: "utf8",
        windowsHide: true,
        timeout: 30_000,
      });
      assert.ifError(simMissing.error);
      assert.equal(
        simMissing.status,
        2,
        `Expected exit code 2 for MORROW_SIMULATE_MISSING_WEBVIEW2=1, got ${simMissing.status}`,
      );
      assert.equal(queryUninstallInstallLocation(), null, "Aborted installer created Uninstall registration");

      // 2. Silent NSIS install and artifact/license/icon verification.
      execFileSync(winPacked.setupPath, ["/S"], {
        env: isoEnv,
        windowsHide: true,
        timeout: 120_000,
      });
      const installDir = queryUninstallInstallLocation();
      assert.ok(installDir && fs.existsSync(installDir), `Missing silent install directory: ${installDir}`);
      const installedLauncher = path.join(installDir, INSTALLED_LAUNCHER);
      assert.ok(fs.existsSync(installedLauncher), `Missing installed launcher: ${installedLauncher}`);
      for (const rel of [
        "morrow-mcp-native.exe",
        "morrow-template-list.exe",
        "morrow-local-folder-list.exe",
        "Uninstall.exe",
        "app/renderer/index.html",
        "app/renderer/features-catalog.js",
        "app/shared",
        "app/resources",
      ]) {
        assert.ok(fs.existsSync(path.join(installDir, rel)), `Missing installed Windows file: ${rel}`);
      }
      const installedEntries = assertZeroNodeOrElectron(installDir);
      const crateNoticeCount = assertLicensesComplete(
        path.join(installDir, "licenses"),
        WINDOWS_CRATES,
        WIN_TARGET,
      );
      const iconInfo = await verifyWindowsIcon(installedLauncher, path.join(ROOT, "build", "icon.ico"), {
        version: pkg.version,
        productName: PRODUCT_NAME,
        companyName: typeof pkg.author === "object" ? pkg.author.name : pkg.author || "Leo Ho",
      });

      // 3. Plant a directory junction -> Uninstall.exe /S un.CheckTree must refuse deletion.
      const outsideTarget = path.join(scratchRoot, "outside-junction-target");
      fs.mkdirSync(outsideTarget, { recursive: true });
      const sentinelFile = path.join(outsideTarget, "keep.txt");
      fs.writeFileSync(sentinelFile, "must-not-be-deleted", "utf8");
      const junctionPath = path.join(installDir, "app", "test-junction");
      fs.symlinkSync(outsideTarget, junctionPath, "junction");

      await runNsisUninstallerAndWait(path.join(installDir, "Uninstall.exe"), isoEnv);
      assert.ok(fs.existsSync(installedLauncher), "Uninstaller deleted launcher despite planted junction");
      assert.ok(fs.existsSync(junctionPath), "Uninstaller deleted junction");
      assert.equal(fs.readFileSync(sentinelFile, "utf8"), "must-not-be-deleted", "Uninstaller followed junction target");
      assert.equal(queryUninstallInstallLocation(), installDir, "Failed uninstaller cleared Uninstall registry key");

      // 4. Remove junction -> clean uninstall -> reinstall for Gates B-F.
      fs.rmdirSync(junctionPath);
      assert.equal(fs.readFileSync(sentinelFile, "utf8"), "must-not-be-deleted");
      await runNsisUninstallerAndWait(path.join(installDir, "Uninstall.exe"), isoEnv);
      assert.equal(fs.existsSync(installDir), false, `Clean uninstall left ${installDir} behind`);
      assert.equal(queryUninstallInstallLocation(), null, "Clean uninstall left Uninstall registry key");

      execFileSync(winPacked.setupPath, ["/S"], {
        env: isoEnv,
        windowsHide: true,
        timeout: 120_000,
      });
      const reinstalledDir = queryUninstallInstallLocation();
      assert.equal(reinstalledDir, installDir, "Reinstall did not restore expected InstallLocation");
      assert.ok(fs.existsSync(installedLauncher), "Reinstall did not restore Morrow Mail.exe");

      windowsArtifact = {
        setupName: path.basename(winPacked.setupPath),
        setupSha256: sha256File(winPacked.setupPath),
        portableName: path.basename(winPacked.portablePath),
        portableSha256: sha256File(winPacked.portablePath),
        installDir,
        installedEntries,
        crateNoticeCount,
        iconGroups: iconInfo.groups,
        missingWebView2ExitCode: simMissing.status,
        junctionUninstallRefused: true,
        cleanUninstallVerified: true,
        reinstalledForDownstreamGates: true,
        feedCheck,
      };
    } catch (error) {
      fs.rmSync(installRoot, { recursive: true, force: true, maxRetries: 5 });
      throw error;
    } finally {
      fs.rmSync(scratchRoot, { recursive: true, force: true, maxRetries: 5 });
    }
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

async function verifyInstalledMcpLoopback(mcpExe, scratch, env) {
  const bridgePort = 47831;
  const installationId = "11111111-2222-4333-8444-555555555555";
  const reqId1 = "aaaaaaaa-bbbb-4ccc-8ddd-111111111111";
  const reqId2 = "aaaaaaaa-bbbb-4ccc-8ddd-222222222222";
  const tokenA = `mmb_v1_wininst01.${"a".repeat(48)}`;
  const tokenB = `mmb_v1_wininst02.${"b".repeat(48)}`;
  const verifierHex = (tok) => crypto.createHash("sha256").update(`morrow-bot-v1\0${tok}`).digest("hex");

  const bridgeTargetDir = resolveTargetDir(ROOT, "rust/bot-mcp-parity");
  execFileSync(
    process.env.CARGO || "cargo",
    ["build", "--locked", "--offline", "--manifest-path", path.join(ROOT, "rust/bot-mcp-parity/Cargo.toml"), "--target-dir", bridgeTargetDir, "--example", "clean_host_bridge"],
    { cwd: ROOT, stdio: "inherit" },
  );
  const bridgeExe = path.join(bridgeTargetDir, "debug/examples/clean_host_bridge.exe");

  const mcpDir = path.join(scratch, "installed-mcp");
  fs.mkdirSync(mcpDir, { recursive: true });
  const tokenFile = path.join(mcpDir, "bridge-token");
  const storePath = path.join(mcpDir, "bridge-store.json");
  fs.writeFileSync(tokenFile, tokenA, { mode: 0o600 });

  const writeStore = (grants) => {
    fs.writeFileSync(storePath, JSON.stringify({
      enabled: true,
      installationId,
      grants,
    }, null, 2), { mode: 0o600 });
  };
  const grantA = {
    keyId: "wininst01",
    clientId: "client-win-a",
    installationId,
    verifier: verifierHex(tokenA),
    revision: 1,
    revokedAt: null,
    accountIds: ["synthetic-alpha"],
    capabilities: ["accounts.read", "mail.headers.read", "mail.send", "mail.archive"],
    maxWrites: 1,
  };
  writeStore([grantA]);

  const bridgeProc = spawn(bridgeExe, [storePath, "--port", String(bridgePort)], {
    cwd: ROOT,
    env,
    windowsHide: true,
    stdio: ["pipe", "pipe", "pipe"],
  });
  let bridgeErr = "";
  bridgeProc.stderr.on("data", (chunk) => { bridgeErr += chunk.toString("utf8"); });
  const bridgeExited = once(bridgeProc, "close");

  try {
    const boundPort = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`Bridge startup timeout; stderr=${bridgeErr}`)), 10_000);
      bridgeProc.stdout.once("data", (chunk) => {
        clearTimeout(timer);
        resolve(Number(chunk.toString("utf8").trim()));
      });
      bridgeProc.once("error", (err) => { clearTimeout(timer); reject(err); });
      bridgeProc.once("close", (code) => { clearTimeout(timer); reject(new Error(`Bridge exited early (${code}): ${bridgeErr}`)); });
    });
    assert.equal(boundPort, bridgePort);

    const client = spawn(mcpExe, ["--token-file", tokenFile, "--installation", installationId], {
      cwd: mcpDir,
      env,
      windowsHide: true,
      stdio: ["pipe", "pipe", "pipe"],
    });
    const reader = createInterface({ input: client.stdout });
    const lines = reader[Symbol.asyncIterator]();
    let mcpErr = "";
    client.stdin.on("error", () => {});
    client.stderr.on("data", (chunk) => { mcpErr += chunk.toString("utf8"); });
    const closed = once(client, "close");
    const deadline = setTimeout(() => {
      try { client.kill("SIGKILL"); } catch {}
    }, 20_000);

    const rpc = async (method, params, id) => {
      client.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
      const { done, value } = await lines.next();
      assert.equal(done, false, `Unexpected EOF from installed morrow-mcp-native.exe; stderr=${mcpErr}`);
      const msg = JSON.parse(value);
      assert.equal(msg.id, id);
      return msg;
    };
    const parseEnv = (reply) => JSON.parse(reply.result.content[0].text);

    try {
      let nextId = 1;
      const init = await rpc("initialize", {
        protocolVersion: "2025-11-25",
        capabilities: {},
        clientInfo: { name: "win-installed-gate-b", version: "1.0" },
      }, nextId++);
      assert.equal(init.result.serverInfo.name, "morrow-mail");
      client.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized", params: {} })}\n`);

      const listed = await rpc("tools/list", { _meta: {} }, nextId++);
      assert.ok(listed.result.tools.some((t) => t.name === "morrow_mail_send"));

      const acc1 = parseEnv(await rpc("tools/call", { name: "morrow_accounts_list", arguments: {} }, nextId++));
      assert.equal(acc1.ok, true);
      assert.equal(acc1.data.accounts[0].accountId, "synthetic-alpha");

      // Rotate grant A -> B and verify stale token fails, rotated token succeeds.
      const grantB = {
        ...grantA,
        keyId: "wininst02",
        clientId: "client-win-b",
        verifier: verifierHex(tokenB),
        revision: 2,
      };
      writeStore([{ ...grantA, revokedAt: "2026-12-06T00:00:00Z" }, grantB]);
      const stale = parseEnv(await rpc("tools/call", { name: "morrow_accounts_list", arguments: {} }, nextId++));
      assert.equal(stale.ok, false);
      assert.equal(stale.error.code, "UNAUTHENTICATED");

      fs.writeFileSync(tokenFile, tokenB, { mode: 0o600 });
      const rotated = parseEnv(await rpc("tools/call", { name: "morrow_accounts_list", arguments: {} }, nextId++));
      assert.equal(rotated.ok, true);

      // Write idempotency on unknown outcome + maxWrites budget enforcement.
      const sendArgs = {
        accountId: "synthetic-alpha",
        to: ["recipient@example.invalid"],
        subject: "Installed Win MCP Idempotency",
        bodyText: "Synthetic write body",
        requestId: reqId1,
      };
      const send1 = parseEnv(await rpc("tools/call", { name: "morrow_mail_send", arguments: sendArgs }, nextId++));
      assert.equal(send1.ok, false);
      assert.equal(send1.error.code, "SEND_OUTCOME_UNKNOWN");
      const replay1 = parseEnv(await rpc("tools/call", { name: "morrow_mail_send", arguments: sendArgs }, nextId++));
      assert.equal(replay1.ok, false);
      assert.equal(replay1.error.auditId, send1.error.auditId);

      const overBudget = parseEnv(await rpc("tools/call", {
        name: "morrow_mail_send",
        arguments: { ...sendArgs, requestId: reqId2 },
      }, nextId++));
      assert.equal(overBudget.ok, false);
      assert.equal(overBudget.error.code, "RATE_LIMITED");

      // Revoke grant B and verify fail-closed rejection.
      writeStore([{ ...grantB, revokedAt: "2026-12-06T00:05:00Z" }]);
      const revoked = parseEnv(await rpc("tools/call", { name: "morrow_accounts_list", arguments: {} }, nextId++));
      assert.equal(revoked.ok, false);
      assert.equal(revoked.error.code, "UNAUTHENTICATED");

      client.stdin.end();
      const [code] = await closed;
      assert.equal(code, 0, `Installed morrow-mcp-native.exe exited with ${code}: ${mcpErr}`);
    } finally {
      clearTimeout(deadline);
      reader.close();
      if (client.exitCode === null && client.signalCode === null) {
        try { client.kill("SIGKILL"); } catch {}
      }
    }
  } finally {
    if (bridgeProc.exitCode === null && bridgeProc.signalCode === null) {
      bridgeProc.stdin.end("\n");
      const settled = await Promise.race([bridgeExited, new Promise((r) => setTimeout(() => r(null), 5_000))]);
      if (settled === null) {
        try { bridgeProc.kill("SIGKILL"); } catch {}
        await bridgeExited;
      }
    }
  }
}

async function runWindowsGateB() {
  const { installDir, appExe, mcpExe } = resolveInstalledWindowsApp();
  const portableExe = path.join(ROOT, "dist", "rust-candidate", "Morrow-Mail.exe");
  assert.ok(fs.existsSync(portableExe), `Missing portable Windows executable at ${portableExe} (run Gate A first)`);

  const tmpRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-b-win-")));
  const profileDir = fs.realpathSync.native(fs.mkdtempSync(path.join(tmpRoot, "morrow-dev-profile-gateb-")));
  const siProfileDir = fs.realpathSync.native(fs.mkdtempSync(path.join(tmpRoot, "morrow-dev-profile-si-")));
  const portableProfileDir = fs.realpathSync.native(fs.mkdtempSync(path.join(tmpRoot, "morrow-dev-profile-port-")));

  let seededProtocolSentinel = false;
  try {
    const homeDir = path.join(tmpRoot, "home");
    fs.mkdirSync(homeDir, { recursive: true });
    const env = cleanHostEnv(homeDir, tmpRoot);
    assertCleanPathNoNodeOrElectron(env);

    // 1. Installed Morrow Mail.exe WebView2 UI, script-disabled Receipt PDF & startup recovery.
    const dbPath = seedSyntheticLiveProfile(profileDir, "windows");
    const beforeSha = sha256File(dbPath);
    const { targetApp, markerRel } = seedStartupRecoveryFixture(profileDir, "windows");
    const launch = await launchBundledAppAndMeasure(
      appExe,
      ["--live-profile", profileDir, "--smoke"],
      env,
    );
    const combinedLogs = `${launch.stdout}\n${launch.stderr}`;
    assert.ok(
      combinedLogs.includes("WebView2 Live non-credential Rust IPC handlers passed in WebView2"),
      `Installed Windows bundle did not pass WebView2 live smoke: ${combinedLogs}`,
    );
    assert.ok(
      combinedLogs.includes("WebView2 synthetic Receipt PDF passed (render, Save refusal, cancel, reopen)"),
      `Installed Windows bundle did not pass Receipt PDF check: ${combinedLogs}`,
    );
    assert.equal(fs.readFileSync(path.join(targetApp, markerRel), "utf8"), "restored-bundle");
    assert.equal(sha256File(dbPath), beforeSha, "Gate B live smoke mutated synthetic mail.sqlite");
    assert.equal(
      combinedLogs.includes("Quarterly Invoice")
        || combinedLogs.includes("Please review invoice #42")
        || combinedLogs.includes("東京"),
      false,
      "Installed app output must not leak synthetic email plaintext",
    );

    // 2. Real secondary-process morrow-message:// single-instance loopback wakeup.
    seedSyntheticLiveProfile(siProfileDir, "windows");
    const uri = mintSyntheticLiveLink(siProfileDir);
    const primary = spawn(appExe, ["--live-profile", siProfileDir], {
      cwd: ROOT,
      env,
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    });
    const primaryClosed = once(primary, "close");
    try {
      const handoffPath = path.join(siProfileDir, "morrow-instance.handoff");
      const deadline = Date.now() + 15_000;
      while (Date.now() < deadline) {
        if (primary.exitCode !== null) {
          throw new Error(`Primary instance exited early (${primary.exitCode})`);
        }
        if (fs.existsSync(handoffPath)) break;
        await new Promise((r) => setTimeout(r, 50));
      }
      assert.ok(fs.existsSync(handoffPath), "Primary instance did not publish morrow-instance.handoff");

      const secondary = spawnSync(appExe, ["--live-profile", siProfileDir, uri], {
        cwd: ROOT,
        env,
        encoding: "utf8",
        timeout: 15_000,
        windowsHide: true,
      });
      assert.ifError(secondary.error);
      assert.equal(
        secondary.status,
        0,
        `Secondary morrow-message:// handoff exited ${secondary.status}: ${secondary.stderr}`,
      );
    } finally {
      if (primary.exitCode === null && primary.signalCode === null && primary.pid) {
        spawnSync("taskkill.exe", ["/PID", String(primary.pid)], { windowsHide: true, timeout: 5_000 });
        const exited = await Promise.race([primaryClosed, new Promise((r) => setTimeout(() => r(null), 8_000))]);
        if (exited === null) {
          spawnSync("taskkill.exe", ["/PID", String(primary.pid), "/T", "/F"], { windowsHide: true, timeout: 5_000 });
          await primaryClosed;
        }
      }
    }

    // 3. Portable Morrow-Mail.exe runs under zero-Node PATH and never overwrites protocol associations.
    const existingProtocolCmd = queryRegistryValue(WINDOWS_PROTOCOL_CMD_REG_KEY, null);
    const sentinelCmd = '"C:\\Sentinel\\other.exe" "%1"';
    if (existingProtocolCmd === null) {
      writeRegistryDefault(WINDOWS_PROTOCOL_CMD_REG_KEY, sentinelCmd);
      seededProtocolSentinel = true;
    }
    const expectedProtocolCmd = existingProtocolCmd ?? sentinelCmd;

    const portableDbPath = seedSyntheticLiveProfile(portableProfileDir, "windows");
    const beforePortableMailSha = sha256File(portableDbPath);
    const {
      targetApp: portableTargetApp,
      markerRel: portableMarkerRel,
    } = seedStartupRecoveryFixture(portableProfileDir, "windows");
    await launchBundledAppAndMeasure(
      portableExe,
      ["--live-profile", portableProfileDir, "--smoke"],
      env,
    );
    assert.equal(
      fs.readFileSync(path.join(portableTargetApp, portableMarkerRel), "utf8"),
      "restored-bundle",
      "Portable Windows EXE did not restore interrupted swap backup",
    );
    const portableSettings = JSON.parse(
      fs.readFileSync(path.join(portableProfileDir, "settings.json"), "utf8"),
    );
    assert.equal(portableSettings.theme, "dark", "Portable Windows EXE did not persist live smoke theme");
    const portableReaderState = JSON.parse(
      fs.readFileSync(path.join(portableProfileDir, "reader-window-state.json"), "utf8"),
    );
    assert.equal(portableReaderState.width, 900, "Portable Windows EXE did not persist live reader bounds");
    assert.equal(
      sha256File(portableDbPath),
      beforePortableMailSha,
      "Portable Windows EXE live smoke mutated synthetic mail.sqlite",
    );
    assert.equal(
      queryRegistryValue(WINDOWS_PROTOCOL_CMD_REG_KEY, null),
      expectedProtocolCmd,
      "Portable Windows EXE overwrote morrow-message protocol association",
    );

    // 4. Installed morrow-mcp-native.exe (--help + loopback 127.0.0.1:47831 grant/rotate/revoke/idempotency).
    const mcpCheck = spawnSync(mcpExe, ["--help"], {
      env,
      encoding: "utf8",
      timeout: 10_000,
      windowsHide: true,
    });
    assert.equal(mcpCheck.error, undefined, `morrow-mcp-native.exe spawn error: ${mcpCheck.error?.message}`);
    assert.equal(mcpCheck.signal, null, `morrow-mcp-native.exe terminated by signal ${mcpCheck.signal}`);
    assert.ok((mcpCheck.stderr || "").includes("--token-file"), `Unexpected morrow-mcp-native.exe stderr: ${mcpCheck.stderr}`);
    await verifyInstalledMcpLoopback(mcpExe, tmpRoot, env);

    return {
      installedMcpLoopbackCheck: {
        installDir,
        appExe,
        mcpExe,
        portableExe,
        cleanPathVerified: true,
        webview2AndScriptDisabledPdfOk: true,
        singleInstanceLoopbackWakeupOk: true,
        portableProtocolPreserved: true,
        installedMcpLoopbackVerified: true,
        mailDbHashUnchanged: true,
      },
    };
  } finally {
    if (seededProtocolSentinel) {
      deleteRegistryKey(WINDOWS_PROTOCOL_REG_KEY);
    }
    fs.rmSync(tmpRoot, { recursive: true, force: true, maxRetries: 5 });
  }
}

function verifyRealWindowsCurrentUserDpapi(tmpRoot) {
  const dpapiLocalAppData = path.join(tmpRoot, "dpapi-localappdata");
  const dpapiAppData = path.join(tmpRoot, "dpapi-appdata");
  const dpapiHome = path.join(tmpRoot, "dpapi-home");
  fs.mkdirSync(dpapiLocalAppData, { recursive: true });
  fs.mkdirSync(dpapiAppData, { recursive: true });
  fs.mkdirSync(dpapiHome, { recursive: true });

  const cargoEnv = {
    ...process.env,
    HOME: dpapiHome,
    USERPROFILE: dpapiHome,
    LOCALAPPDATA: dpapiLocalAppData,
    APPDATA: dpapiAppData,
    CARGO_HOME: process.env.CARGO_HOME || path.join(os.homedir(), ".cargo"),
    RUSTUP_HOME: process.env.RUSTUP_HOME || path.join(os.homedir(), ".rustup"),
    TMPDIR: tmpRoot,
    TMP: tmpRoot,
    TEMP: tmpRoot,
  };
  execFileSync(
    process.env.CARGO || "cargo",
    [
      "test",
      "--locked",
      "--offline",
      "--manifest-path",
      path.join(ROOT, "rust/secrets-store/Cargo.toml"),
      "windows_dpapi_real_roundtrip_migration_and_tamper_rejection",
    ],
    { cwd: ROOT, env: cargoEnv, stdio: "inherit" },
  );

  // Verify real CurrentUser DPAPI v1 legacy_dpapi_filename ('a:b' vs 'a_b') read-only + v2 collision-free naming.
  const winSecretsEnv = { ...cargoEnv };
  delete winSecretsEnv.MORROW_MAIL_SECRETS;
  const sentinel = "synthetic-dpapi-v1-a-colon-b";
  dpapiWriteV1(winSecretsEnv, "a:b", sentinel);
  assert.equal(dpapiReadV1(winSecretsEnv, "a:b"), sentinel);
  const legacyV1Path = path.join(dpapiLocalAppData, "morrow-mail", "secrets", "morrow-mail_a_b");
  assert.ok(fs.existsSync(legacyV1Path), `Expected real DPAPI v1 file at ${legacyV1Path}`);
  const beforeSha = sha256File(legacyV1Path);
  assert.equal(dpapiReadV1(winSecretsEnv, "a:b"), sentinel);
  assert.equal(sha256File(legacyV1Path), beforeSha, "Reading legacy DPAPI v1 file mutated its bytes");
  assert.notEqual(
    computeDpapiV2Filename("morrow-mail", "a:b"),
    computeDpapiV2Filename("morrow-mail", "a_b"),
    "DPAPI v2 filenames must not collide between a:b and a_b",
  );
}

function dpapiWriteV1(env, account, secret) {
  const esc = (v) => String(v).replace(/'/g, "''");
  const target = esc(`morrow-mail:${account}`);
  const val = esc(secret);
  const ps = [
    "$ErrorActionPreference='Stop'",
    "Add-Type -AssemblyName System.Security",
    `$bytes = [Text.Encoding]::UTF8.GetBytes('${val}')`,
    "$dir = Join-Path $env:LOCALAPPDATA 'morrow-mail\\secrets'",
    "New-Item -ItemType Directory -Force -Path $dir | Out-Null",
    `$path = Join-Path $dir ('${target}' -replace '[^A-Za-z0-9._-]','_')`,
    "$prot = [Security.Cryptography.ProtectedData]::Protect($bytes, $null, 'CurrentUser')",
    "[IO.File]::WriteAllBytes($path, $prot)",
  ].join("\n");
  const res = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", ps], {
    cwd: ROOT,
    env,
    encoding: "utf8",
    windowsHide: true,
    timeout: 30000,
  });
  assert.equal(res.status, 0, res.stderr || res.stdout || "DPAPI v1 write failed");
}

function dpapiReadV1(env, account) {
  const esc = (v) => String(v).replace(/'/g, "''");
  const target = esc(`morrow-mail:${account}`);
  const ps = [
    "$ErrorActionPreference='Stop'",
    "Add-Type -AssemblyName System.Security",
    "$dir = Join-Path $env:LOCALAPPDATA 'morrow-mail\\secrets'",
    `$path = Join-Path $dir ('${target}' -replace '[^A-Za-z0-9._-]','_')`,
    "if (-not (Test-Path -LiteralPath $path)) { exit 2 }",
    "$prot = [IO.File]::ReadAllBytes($path)",
    "$bytes = [Security.Cryptography.ProtectedData]::Unprotect($prot, $null, 'CurrentUser')",
    "[Console]::Out.Write([Text.Encoding]::UTF8.GetString($bytes))",
  ].join("\n");
  const res = spawnSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", ps], {
    cwd: ROOT,
    env,
    encoding: "utf8",
    windowsHide: true,
    timeout: 30000,
  });
  assert.equal(res.status, 0, res.stderr || res.stdout || "DPAPI v1 read failed");
  return res.stdout;
}

function verifyElectronLegacyDpapiRead(profileDir) {
  const isoLocal = path.join(profileDir, "electron-dpapi-localappdata");
  const isoAppData = path.join(profileDir, "electron-dpapi-appdata");
  const isoHome = path.join(profileDir, "electron-dpapi-home");
  fs.mkdirSync(isoLocal, { recursive: true });
  fs.mkdirSync(isoAppData, { recursive: true });
  fs.mkdirSync(isoHome, { recursive: true });
  const env = {
    ...process.env,
    HOME: isoHome,
    USERPROFILE: isoHome,
    LOCALAPPDATA: isoLocal,
    APPDATA: isoAppData,
  };
  delete env.MORROW_MAIL_SECRETS;
  dpapiWriteV1(env, "acc:gmail", "synthetic-gate-e-dpapi");
  assert.equal(dpapiReadV1(env, "acc:gmail"), "synthetic-gate-e-dpapi");
  const v1File = path.join(isoLocal, "morrow-mail", "secrets", "morrow-mail_acc_gmail");
  assert.ok(fs.existsSync(v1File), "Missing isolated Electron DPAPI v1 file");
  const beforeSha = sha256File(v1File);
  assert.equal(dpapiReadV1(env, "acc:gmail"), "synthetic-gate-e-dpapi");
  assert.equal(sha256File(v1File), beforeSha, "Electron DPAPI read mutated legacy file");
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
      const combinedLogs = `${launch.stdout}\n${launch.stderr}`;
      assert.equal(
        combinedLogs.includes("Quarterly Invoice")
          || combinedLogs.includes("Please review invoice #42")
          || combinedLogs.includes("東京"),
        false,
        "App output must not leak synthetic email plaintext",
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
  } else if (targetPlatform === "windows" && process.platform === "win32") {
    const { installedMcpLoopbackCheck } = await runWindowsGateB(opts);
    bundledAppCheck = installedMcpLoopbackCheck;
    status = "pass";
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
  if (
    (targetPlatform === "macos" && process.platform === "darwin" && process.arch === "arm64")
    || (targetPlatform === "windows" && process.platform === "win32")
  ) {
    const isWin = targetPlatform === "windows";
    const appExe = isWin
      ? resolveInstalledWindowsApp().appExe
      : path.join(
        ROOT,
        "dist",
        "rust-candidate",
        "mac-arm64",
        "Morrow Mail.app",
        "Contents",
        "MacOS",
        "morrow-desktop-macos",
      );
    assert.ok(fs.existsSync(appExe), `Missing bundled/installed app at ${appExe} (run Gate A first)`);
    const tmpRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-c-")));
    try {
      const homeDir = path.join(tmpRoot, "home");
      fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
      const env = cleanHostEnv(homeDir, tmpRoot);
      assertCleanPathNoNodeOrElectron(env);
      const cold = await launchBundledAppAndMeasure(appExe, ["--smoke"], env);
      const warm = await launchBundledAppAndMeasure(appExe, ["--smoke"], env);
      const baselineMiB = ELECTRON_BASELINE_RSS_MIB[targetPlatform];
      if (isWin) {
        packagedLaunchMetrics = {
          metricBasis: "win32-job-peak-commit+main-peak-ws+summed-ws-guardrail",
          coldElapsedMs: cold.elapsedMs,
          coldPeakRssMiB: cold.peakJobCommitMiB,
          coldPeakJobCommitBytes: cold.peakJobCommitBytes,
          coldPeakJobCommitMiB: cold.peakJobCommitMiB,
          coldMainPeakRssBytes: cold.mainPeakRssBytes,
          coldMainPeakRssMiB: cold.mainPeakRssMiB,
          coldSummedWorkingSetBytes: cold.summedWorkingSetBytes,
          coldSummedWorkingSetMiB: cold.summedWorkingSetMiB,
          coldPeakProcesses: cold.peakProcesses,
          warmElapsedMs: warm.elapsedMs,
          warmPeakRssMiB: warm.peakJobCommitMiB,
          warmPeakJobCommitBytes: warm.peakJobCommitBytes,
          warmPeakJobCommitMiB: warm.peakJobCommitMiB,
          warmMainPeakRssBytes: warm.mainPeakRssBytes,
          warmMainPeakRssMiB: warm.mainPeakRssMiB,
          warmSummedWorkingSetBytes: warm.summedWorkingSetBytes,
          warmSummedWorkingSetMiB: warm.summedWorkingSetMiB,
          warmPeakProcesses: warm.peakProcesses,
          electronBaselineMiB: baselineMiB,
          electronMainBaselineMiB: ELECTRON_WINDOWS_MAIN_BASELINE_RSS_MIB,
          summedWorkingSetCeilingMiB: WINDOWS_WEBVIEW2_SUMMED_WS_CEILING_MIB,
          zeroOrphanProcesses: true,
        };
        try {
          assert.ok(
            cold.peakJobCommitBytes > 0
              && warm.peakJobCommitBytes > 0
              && cold.mainPeakRssBytes > 0
              && warm.mainPeakRssBytes > 0
              && cold.summedWorkingSetBytes > 0
              && warm.summedWorkingSetBytes > 0,
            `Expected positive Windows memory telemetry, got cold=${JSON.stringify({
              job: cold.peakJobCommitBytes,
              main: cold.mainPeakRssBytes,
              ws: cold.summedWorkingSetBytes,
            })}, warm=${JSON.stringify({
              job: warm.peakJobCommitBytes,
              main: warm.mainPeakRssBytes,
              ws: warm.summedWorkingSetBytes,
            })}`,
          );
          assert.ok(
            cold.peakJobCommitMiB <= baselineMiB && warm.peakJobCommitMiB <= baselineMiB,
            `Windows Job peak commit (${cold.peakJobCommitMiB}/${warm.peakJobCommitMiB} MiB) exceeded Electron baseline (${baselineMiB} MiB)`,
          );
          assert.ok(
            cold.mainPeakRssMiB <= ELECTRON_WINDOWS_MAIN_BASELINE_RSS_MIB
              && warm.mainPeakRssMiB <= ELECTRON_WINDOWS_MAIN_BASELINE_RSS_MIB,
            `Windows main-process peak RSS (${cold.mainPeakRssMiB}/${warm.mainPeakRssMiB} MiB) exceeded Electron Browser baseline (${ELECTRON_WINDOWS_MAIN_BASELINE_RSS_MIB} MiB)`,
          );
          assert.ok(
            cold.summedWorkingSetMiB <= WINDOWS_WEBVIEW2_SUMMED_WS_CEILING_MIB
              && warm.summedWorkingSetMiB <= WINDOWS_WEBVIEW2_SUMMED_WS_CEILING_MIB,
            `Windows WebView2 summed working set (${cold.summedWorkingSetMiB}/${warm.summedWorkingSetMiB} MiB) exceeded guardrail (${WINDOWS_WEBVIEW2_SUMMED_WS_CEILING_MIB} MiB)`,
          );
        } catch (err) {
          err.diagnostics = {
            scale: opts.scale,
            kernelChecksumCount: Object.keys(kernelDigests).length,
            kernelDigests,
            benchDesktop,
            packagedLaunchMetrics,
          };
          throw err;
        }
      } else {
        packagedLaunchMetrics = {
          coldElapsedMs: cold.elapsedMs,
          coldPeakRssMiB: cold.peakRssMiB,
          warmElapsedMs: warm.elapsedMs,
          warmPeakRssMiB: warm.peakRssMiB,
          electronBaselineMiB: baselineMiB,
          zeroOrphanProcesses: true,
        };
        try {
          assert.ok(
            cold.peakRssBytes > 0 && warm.peakRssBytes > 0,
            `Expected positive sampled RSS bytes, got cold=${cold.peakRssBytes}, warm=${warm.peakRssBytes}`,
          );
          assert.ok(
            cold.peakRssMiB <= baselineMiB && warm.peakRssMiB <= baselineMiB,
            `Native RSS (${cold.peakRssMiB}/${warm.peakRssMiB} MiB) exceeded Electron baseline (${baselineMiB} MiB)`,
          );
        } catch (err) {
          err.diagnostics = {
            scale: opts.scale,
            kernelChecksumCount: Object.keys(kernelDigests).length,
            kernelDigests,
            benchDesktop,
            packagedLaunchMetrics,
          };
          throw err;
        }
      }
      status = "pass";
    } finally {
      fs.rmSync(tmpRoot, { recursive: true, force: true, maxRetries: 3 });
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
  const targetDir = resolveTargetDir(ROOT, "rust/startup-upgrade-fixture");
  execFileSync(
    process.env.CARGO || "cargo",
    ["build", "--locked", "--offline", "--manifest-path", manifest, "--target-dir", targetDir, "--example", "legacy_cutover"],
    { cwd: ROOT, stdio: "inherit" },
  );
  const suffix = process.platform === "win32" ? ".exe" : "";
  return path.join(targetDir, "debug/examples", `legacy_cutover${suffix}`);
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
    let rustLiveProfileSmoke = targetPlatform === "windows"
      ? "deferred (requires packaged Windows runner verification)"
      : "deferred (requires darwin arm64 packed bundle)";
    let realWindowsDpapiVerified = false;
    let status = "deferred";

    if (
      (targetPlatform === "macos" && process.platform === "darwin" && process.arch === "arm64")
      || (targetPlatform === "windows" && process.platform === "win32")
    ) {
      const isWin = targetPlatform === "windows";
      const packedAppExe = isWin
        ? resolveInstalledWindowsApp().appExe
        : path.join(
          ROOT,
          "dist",
          "rust-candidate",
          "mac-arm64",
          "Morrow Mail.app",
          "Contents",
          "MacOS",
          "morrow-desktop-macos",
        );
      assert.ok(fs.existsSync(packedAppExe), `Missing launcher at ${packedAppExe} (run Gate A first)`);

      if (isWin) {
        verifyRealWindowsCurrentUserDpapi(tmpRoot);
        realWindowsDpapiVerified = true;
        seedWindowsLiveExtras(profileDir, { includeSecondAccount: false, includeMessages: false });
        seedStartupRecoveryFixture(profileDir, "windows");
      }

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
      const combinedLogs = `${launch.stdout}\n${launch.stderr}`;
      const expectedBanner = isWin
        ? "Live non-credential Rust IPC handlers passed in WebView2"
        : "Live non-credential Rust IPC handlers passed in WKWebView";
      assert.ok(
        combinedLogs.includes(expectedBanner),
        `Packed bundle did not pass Gate D live profile smoke: ${combinedLogs}`,
      );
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

      rustLiveProfileSmoke = isWin
        ? "passed (installed Morrow Mail.exe --live-profile --smoke)"
        : "passed (packaged morrow-desktop-macos --live-profile --smoke)";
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
      realWindowsDpapiVerified,
      rustLiveProfileSmoke,
    };
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
}

async function runGateE(opts, targetPlatform = resolveTargetPlatform(opts?.platform || "auto")) {
  // Verify SQLite schema forward/backward read/write compatibility independently of Electron package scripts.
  if (opts.dryCheck) {
    const schemaDb = new DatabaseSync(":memory:");
    try {
      schemaDb.exec(`
        CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY CHECK (id = 1), generation TEXT NOT NULL, sequence INTEGER NOT NULL);
        CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, is_draft INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, status TEXT NOT NULL);
        INSERT INTO morrow_storage (id, generation, sequence) VALUES (1, 'compat-gen', 0);
        INSERT INTO messages (id, account_id, is_draft) VALUES ('m1', 'a1', 1);
        INSERT INTO scheduled_sends (id, account_id, status) VALUES ('s1', 'a1', 'pending');
      `);
      assert.equal(schemaDb.prepare("PRAGMA integrity_check").get().integrity_check, "ok");
      assert.equal(schemaDb.prepare("SELECT sequence FROM morrow_storage WHERE id = 1").get().sequence, 0);
      schemaDb.prepare("UPDATE morrow_storage SET sequence = 2 WHERE id = 1").run();
      assert.equal(schemaDb.prepare("SELECT sequence FROM morrow_storage WHERE id = 1").get().sequence, 2);
      assert.equal(schemaDb.prepare("SELECT COUNT(*) AS cnt FROM messages WHERE is_draft = 1").get().cnt, 1);
      assert.equal(schemaDb.prepare("SELECT COUNT(*) AS cnt FROM scheduled_sends").get().cnt, 1);
    } finally {
      schemaDb.close();
    }
    return {
      gate: "E",
      status: "pass-dry",
      schemaCompatVerified: true,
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
    let electronLegacyDpapiCompatible = null;
    if (targetPlatform === "windows" && process.platform === "win32") {
      verifyElectronLegacyDpapiRead(profileDir);
      electronLegacyDpapiCompatible = true;
    }
    return {
      gate: "E",
      status: "pass",
      schemaCompatVerified: true,
      upgradedProfileBackwardCompatible: true,
      ...(electronLegacyDpapiCompatible !== null ? { electronLegacyDpapiCompatible } : {}),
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

  // 3. On darwin arm64 or Windows x64, exercise journal rollback on the packaged/installed candidate.
  let packedBundleRollback = targetPlatform === "windows"
    ? "deferred (requires installed Windows runner verification)"
    : "deferred (requires darwin arm64 packed bundle)";
  let status = "deferred";
  if (
    (targetPlatform === "macos" && process.platform === "darwin" && process.arch === "arm64")
    || (targetPlatform === "windows" && process.platform === "win32")
  ) {
    const isWin = targetPlatform === "windows";
    const packedExe = isWin
      ? resolveInstalledWindowsApp().appExe
      : path.join(ROOT, "dist", "rust-candidate", "mac-arm64", "Morrow Mail.app", "Contents", "MacOS", "morrow-desktop-macos");
    assert.ok(fs.existsSync(packedExe), `Missing candidate launcher at ${packedExe} (run Gate A first)`);
    const tmpRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-f-")));
    const profileDir = fs.realpathSync.native(fs.mkdtempSync(path.join(tmpRoot, "morrow-dev-profile-gatef-")));
    try {
      const dbPath = seedSyntheticLiveProfile(profileDir, targetPlatform);
      const beforeMailSha = sha256File(dbPath);
      const { targetApp, markerRel } = seedStartupRecoveryFixture(profileDir, targetPlatform);
      const homeDir = path.join(tmpRoot, "home");
      fs.mkdirSync(homeDir, { recursive: true, mode: 0o700 });
      const args = isWin
        ? ["--live-profile", profileDir, "--smoke"]
        : ["--live-profile", profileDir, "--smoke", mintSyntheticLiveLink(profileDir)];
      const res = await launchBundledAppAndMeasure(
        packedExe,
        args,
        cleanHostEnv(homeDir, tmpRoot),
      );
      if (isWin) {
        assert.ok(res.stdout.includes("WebView2 Live non-credential Rust IPC handlers passed in WebView2"));
        packedBundleRollback = "verified-on-installed-windows-exe";
      } else {
        assert.ok(res.stderr.includes("Live cold-start URL and journal recovery passed"));
        packedBundleRollback = "verified-on-packed-app-bundle";
      }
      assert.equal(fs.readFileSync(path.join(targetApp, markerRel), "utf8"), "restored-bundle");
      assert.equal(sha256File(dbPath), beforeMailSha, "Gate F rollback mutated synthetic mail.sqlite");
      status = "pass";
    } finally {
      fs.rmSync(tmpRoot, { recursive: true, force: true, maxRetries: 3 });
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

async function executeGates(opts, targetPlatform, runners = {
  A: () => runGateA(targetPlatform, opts),
  B: () => runGateB(targetPlatform, opts),
  C: () => runGateC(targetPlatform, opts),
  D: () => runGateD(opts, targetPlatform),
  E: () => runGateE(opts, targetPlatform),
  F: () => runGateF(opts, targetPlatform),
}) {
  const startedAt = new Date().toISOString();
  const revision = execFileSync("git", ["rev-parse", "HEAD"], { cwd: ROOT, encoding: "utf8" }).trim();
  const results = {};
  let fatalError = null;
  let summary = null;

  try {
    for (const gate of ALL_GATES) {
      if (!opts.gates.has(gate)) continue;
      try {
        results[gate] = await runners[gate]();
      } catch (err) {
        fatalError = err;
        results[gate] = {
          gate,
          status: "fail",
          error: err?.message || String(err),
          ...(err?.diagnostics ? { diagnostics: err.diagnostics } : {}),
        };
        break;
      }
    }
  } finally {
    const allPassed = !fatalError
      && [...opts.gates].every((g) => results[g]?.status === "pass" || results[g]?.status === "pass-dry");
    summary = {
      ok: allPassed,
      startedAt,
      completedAt: new Date().toISOString(),
      revision,
      hostPlatform: process.platform,
      hostArch: process.arch,
      targetPlatform,
      dryCheck: opts.dryCheck,
      gatesRequested: [...opts.gates],
      ...(fatalError ? { error: fatalError?.message || String(fatalError) } : {}),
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

  return { summary, fatalError };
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
  const { fatalError } = await executeGates(opts, targetPlatform);
  if (fatalError) {
    throw fatalError;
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
  ELECTRON_WINDOWS_MAIN_BASELINE_RSS_MIB,
  WINDOWS_WEBVIEW2_SUMMED_WS_CEILING_MIB,
  executeGates,
  parseArgs,
  runGateA,
  runGateB,
  runGateC,
  runGateD,
  runGateE,
  runGateF,
};
