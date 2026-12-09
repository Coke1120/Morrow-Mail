"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const path = require("node:path");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

assert.equal(process.platform, "darwin", "Run in a graphical macOS session");
assert.equal(process.arch, "arm64", "Run on macOS ARM64 with native Node.js");

const root = path.resolve(__dirname, "..");
const crate = "rust/desktop-macos";
const manifest = path.join(crate, "Cargo.toml");
const target = resolveTargetDir(root, crate);
const env = { ...process.env, CARGO_TARGET_DIR: target };
const run = (file, args) => execFileSync(file, args, { cwd: root, env, stdio: "inherit" });

run(process.execPath, ["scripts/check-boot-path/feature-catalog.js"]);
run("cargo", ["build", "--locked", "--manifest-path", manifest, "--bins"]);
run(path.join(target, "debug", "morrow-desktop-macos"), [root, "--smoke"]);
