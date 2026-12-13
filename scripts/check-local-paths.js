"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..");

const SCANNED_ROOTS = ["scripts/", "shared/", "renderer/", "rust/", ".github/", "package.json"];
const SCANNED_EXTENSIONS = new Set([
  ".js",
  ".cjs",
  ".mjs",
  ".ts",
  ".rs",
  ".m",
  ".py",
  ".html",
  ".css",
  ".yml",
  ".yaml",
  ".toml",
  ".nsi",
  ".sh",
  ".ps1",
  ".json",
]);
const SKIPPED_FILES = new Set(["package-lock.json", "Cargo.lock", "skills-lock.json"]);
const SKIPPED_PREFIXES = [".agents/", "docs/", "renderer/vendor/"];

// Intentional synthetic fixture usernames already established in unit and browser tests.
const SYNTHETIC_USERNAMES = new Set([".", "..", "alice", "ada", "synthetic"]);

// Construct path fragments dynamically so this guard never self-triggers on its own source.
const USERS_DIR_NAME = "Us" + "ers";
const VOLUMES_DIR_NAME = "Vol" + "umes";
const POSIX_USERS_PREFIX = ["", USERS_DIR_NAME, ""].join("/");
const POSIX_VOLUMES_PREFIX = ["", VOLUMES_DIR_NAME, ""].join("/");
const WIN_SEP = "(?:\\\\\\\\|/|\\\\)";

const POSIX_USER_PATH_RE = new RegExp(
  `(?:^|file://|[^A-Za-z0-9_:\\\\/])(${POSIX_USERS_PREFIX}([^/\\s"'\`<>\\\\\${}]+)(?:/|["'\`\\s]|$))`,
  "g",
);
const WIN_USER_PATH_RE = new RegExp(
  `([A-Za-z]:${WIN_SEP}${USERS_DIR_NAME}${WIN_SEP}([^/\\\\\\s"'\`<>]+))`,
  "g",
);
const VOLUME_PATH_RE = new RegExp(
  `(?:^|file://|[^A-Za-z0-9_\\\\])(${POSIX_VOLUMES_PREFIX}([^/\\s"'\`<>\\\\\${}]+)(?:/|["'\`\\s]|$))`,
  "g",
);

function shouldScanFile(relPath) {
  const normalized = relPath.replace(/\\/g, "/");
  if (SKIPPED_FILES.has(path.posix.basename(normalized))) return false;
  if (SKIPPED_PREFIXES.some((prefix) => normalized.startsWith(prefix))) return false;
  if (/^renderer\/[^/]+\.bundle\.js$/.test(normalized)) return false;
  return SCANNED_EXTENSIONS.has(path.posix.extname(normalized));
}

function listTrackedCodeFiles(repoRoot = root) {
  const raw = execFileSync(
    "git",
    ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", ...SCANNED_ROOTS],
    { cwd: repoRoot, encoding: "utf8", maxBuffer: 16 * 1024 * 1024 },
  );
  return [...new Set(raw.split("\0").filter(Boolean))].filter(shouldScanFile).sort();
}

function scanTextForLocalPaths(relPath, content) {
  const violations = [];
  const lines = String(content).split(/\r?\n/);
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    for (const [kind, pattern] of [
      ["posix-user-path", POSIX_USER_PATH_RE],
      ["windows-user-path", WIN_USER_PATH_RE],
      ["macos-volume-path", VOLUME_PATH_RE],
    ]) {
      pattern.lastIndex = 0;
      let match;
      while ((match = pattern.exec(line)) !== null) {
        const segment = match[2];
        if ((kind === "posix-user-path" || kind === "windows-user-path")
            && SYNTHETIC_USERNAMES.has(segment.toLowerCase())) {
          continue;
        }
        violations.push({
          file: relPath,
          line: i + 1,
          kind,
          match: match[1],
        });
      }
    }
  }
  return violations;
}

function findHardcodedLocalPathViolations(files = listTrackedCodeFiles(), load = (rel) => fs.readFileSync(path.join(root, rel), "utf8")) {
  const violations = [];
  for (const relPath of files) {
    const fullPath = path.join(root, relPath);
    if (!fs.statSync(fullPath, { throwIfNoEntry: false })?.isFile()) continue;
    const text = load(relPath);
    violations.push(...scanTextForLocalPaths(relPath, text));
  }
  return violations;
}

function runSelfTests() {
  const artificialMacPath = ["", USERS_DIR_NAME, "devuser", "Downloads", "secret.txt"].join("/");
  const artificialWinPath = `C:\\\\${USERS_DIR_NAME}\\\\devuser\\\\Desktop\\\\note.txt`;
  const artificialSsdPath = ["", VOLUMES_DIR_NAME, "SSD", "Coding", "repo"].join("/");
  const syntheticMacPath = ["", USERS_DIR_NAME, "alice", "Library", "Application Support", "Morrow Mail"].join("/");
  const syntheticTestPath = ["", USERS_DIR_NAME, "Synthetic", "Morrow-Mail", "scripts", "morrow-mcp.js"].join("/");
  const syntheticWinPath = `c:/${USERS_DIR_NAME}/Ada/notes.txt`;

  const badMac = scanTextForLocalPaths("scripts/synthetic-neg.js", `const p = "${artificialMacPath}";`);
  assert.equal(badMac.length, 1, "Expected macOS hardcoded user path to be flagged");
  assert.equal(badMac[0].kind, "posix-user-path");

  const badFileUrl = scanTextForLocalPaths("scripts/synthetic-neg.js", `const p = "file://${artificialMacPath}";`);
  assert.equal(badFileUrl.length, 1, "Expected file:// hardcoded user path to be flagged");
  assert.equal(badFileUrl[0].kind, "posix-user-path");

  const badWin = scanTextForLocalPaths("scripts/synthetic-neg.js", `const p = "${artificialWinPath}";`);
  assert.equal(badWin.length, 1, "Expected Windows hardcoded user path to be flagged");
  assert.equal(badWin[0].kind, "windows-user-path");

  const badSsd = scanTextForLocalPaths("scripts/synthetic-neg.js", `const p = "${artificialSsdPath}";`);
  assert.equal(badSsd.length, 1, "Expected hardcoded external volume path to be flagged");
  assert.equal(badSsd[0].kind, "macos-volume-path");

  const allowed = scanTextForLocalPaths(
    "scripts/synthetic-ok.js",
    [
      `const a = "${syntheticMacPath}";`,
      `const b = "${syntheticTestPath}";`,
      `const c = "${syntheticWinPath}";`,
      `const d = "/gmail/v1/users/me/messages";`,
    ].join("\n"),
  );
  assert.deepEqual(allowed, [], "Synthetic test paths and Gmail API routes must not trigger false positives");
}

function run() {
  runSelfTests();
  const files = listTrackedCodeFiles();
  assert.ok(files.length > 0, "Expected tracked source/script files for local-path check");
  const violations = findHardcodedLocalPathViolations(files);
  assert.deepEqual(
    violations,
    [],
    `Hardcoded local machine path(s) detected:\n${violations.map((v) => `  ${v.file}:${v.line} [${v.kind}] ${v.match}`).join("\n")}`,
  );
  console.log(`local-paths-ok: scanned ${files.length} files with zero hardcoded local paths`);
}

if (require.main === module) {
  try {
    run();
  } catch (error) {
    console.error(error?.stack || error?.message || String(error));
    process.exitCode = 1;
  }
}

module.exports = {
  findHardcodedLocalPathViolations,
  listTrackedCodeFiles,
  run,
  runSelfTests,
  scanTextForLocalPaths,
  shouldScanFile,
};
