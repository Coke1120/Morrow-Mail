"use strict";

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

function resolveTargetDir(root, crateRel, overrideDir) {
  const raw = (overrideDir && String(overrideDir).trim()) || (process.env.CARGO_TARGET_DIR && process.env.CARGO_TARGET_DIR.trim());
  return raw ? path.resolve(raw) : path.join(root, crateRel, "target");
}

function parseExecutableArtifacts(stdout) {
  const list = [];
  for (const line of String(stdout || "").split(/\r?\n/)) {
    if (!line.trim().startsWith("{")) continue;
    const ev = JSON.parse(line);
    if (ev.reason === "compiler-artifact" && ev.executable) list.push(ev);
  }
  return list;
}

function findCargoExecutable(stdout, targetName) {
  const hit = parseExecutableArtifacts(stdout).find((ev) => !targetName || ev.target?.name === targetName);
  return hit ? hit.executable : null;
}

function createStagingDir(prefix = "morrow-bench-bin-") {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

function stageExecutable(srcPath, destDir, destName = path.basename(srcPath)) {
  const srcStat = fs.lstatSync(srcPath);
  if (!srcStat.isFile()) throw new Error(`Refusing non-regular executable: ${srcPath}`);
  fs.mkdirSync(destDir, { recursive: true, mode: 0o700 });
  const destPath = path.join(destDir, destName);
  if (fs.lstatSync(destPath, { throwIfNoEntry: false })?.isSymbolicLink()) {
    throw new Error(`Refusing symlink staging destination: ${destPath}`);
  }
  fs.copyFileSync(srcPath, destPath);
  if (process.platform !== "win32") fs.chmodSync(destPath, 0o755);
  return destPath;
}

module.exports = {
  resolveTargetDir,
  parseExecutableArtifacts,
  findCargoExecutable,
  createStagingDir,
  stageExecutable,
};
