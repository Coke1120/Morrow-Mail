"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const fixtures = require("./fixtures");

const scripts = path.join(__dirname, "..");
const shards = {
  ...fixtures,
  boot: run => {
    if (process.platform === "win32") {
      run("check-rust-desktop-windows.cjs", 0, ["--windows"]);
      run("check-rust-desktop-windows-live.cjs", 0);
      run("check-rust-windows-package-mcp.cjs", 0);
    }
    if (process.platform === "darwin" && process.arch === "arm64") {
      run("check-rust-desktop-macos.cjs", 0);
      run("check-rust-desktop-macos-live.cjs", 0);
      run("check-rust-macos-package-mcp.cjs", 0);
    }
    run("check-rust-fs-guard.cjs", 0);
    run("check-rust-storage-core.cjs", 0);
    run("check-rust-phase1-wal-runtime.cjs", 0);
    run("check-rust-secrets-store.cjs", 0);
    run("check-rust-updater-policy.cjs", 0);
    run("check-rust-security-invariants.cjs", 0);
    run("check-rust-native-installers.cjs", 0);
    run("check-rust-clean-host-cutover.cjs", 0);
    run("check-rust-cutover-readiness.cjs", 0);
    run("check-rust-packaging-audit.cjs", 0);
    run("check-boot-path.js", 0, ["--inline-checks"]);
  },
};

const compositeShards = {
  "boot-startup": ["startup", "boot"],
};

function isRustCheck(file) {
  return path.basename(file).toLowerCase().includes("rust");
}

function runShard(name, { rustOnly = false } = {}) {
  const started = Date.now();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-" + name + "-"));
  const env = { ...process.env, TMPDIR: tmp, TMP: tmp, TEMP: tmp };
  const filterByRust = rustOnly && name !== "boot";
  try {
    shards[name]((file, timeout = 30_000, args = []) => {
      if (filterByRust && !isRustCheck(file)) return;
      const start = Date.now();
      const result = spawnSync(process.execPath, [path.join(scripts, file), ...args], {
        env, timeout, stdio: "inherit",
      });
      const label = `[${name}] ${file} (${Date.now() - start} ms)`;
      if (result.error) console.error(label, result.error.message);
      assert.ifError(result.error);
      assert.equal(result.status, 0, `${label} failed: ${result.signal || result.status}`);
      console.log(label);
    });
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 3 });
  }
  console.log(`boot-shard-ok ${name} (${Date.now() - started} ms)`);
}

function parseArgs(args) {
  const shardNames = [...Object.keys(shards), ...Object.keys(compositeShards)];
  const usage = `Usage: node scripts/check-boot-path.js [--shard ${shardNames.join("|")}] [--rust-only]`;
  let shard = null;
  let rustOnly = false;
  for (let i = 0; i < args.length; i += 1) {
    const arg = args[i];
    if (arg === "--rust-only") {
      rustOnly = true;
    } else if (arg === "--shard") {
      if (shard !== null || i + 1 >= args.length) throw new Error(usage);
      shard = args[++i];
      if (!shardNames.includes(shard)) throw new Error(usage);
    } else {
      throw new Error(usage);
    }
  }
  return { shard, rustOnly };
}

function runShards(args) {
  const { shard, rustOnly } = parseArgs(args);
  if (shard) {
    if (Object.hasOwn(compositeShards, shard)) {
      const started = Date.now();
      for (const part of compositeShards[shard]) runShard(part, { rustOnly });
      console.log(`boot-shard-ok ${shard} (${Date.now() - started} ms)`);
      return;
    }
    runShard(shard, { rustOnly });
    return;
  }
  // On a single checkout, fixtures using port 47831 or the repository OAuth
  // resource must not overlap. CI gives each shard its own checkout and VM.
  for (const name of Object.keys(shards)) runShard(name, { rustOnly });
  console.log("ui-path-ok");
}

module.exports = { runShards, parseArgs, isRustCheck };
