"use strict";

const { execFileSync } = require("node:child_process");
const { copyFileSync, mkdirSync } = require("node:fs");
const { join, resolve } = require("node:path");
const { Arch } = require("electron-builder");
const { copyRustStandardLibraryNotices } = require("./rust-crate-licenses");
const windowsIcon = require("./windows-icon");

module.exports = async function afterPack(context) {
  if (context.electronPlatformName === "win32") return windowsIcon(context);
  if (context.electronPlatformName !== "darwin" || context.arch === Arch.universal) return;

  const crate = resolve(__dirname, "../rust/mime-decode");
  const target = context.arch === Arch.arm64 ? "aarch64-apple-darwin" : "x86_64-apple-darwin";
  const targetDir = join(crate, "target");
  execFileSync("cargo", ["build", "--locked", "--release", "--target", target, "--target-dir", targetDir],
    { cwd: crate, stdio: "inherit" });

  const resources = join(context.appOutDir, `${context.packager.appInfo.productFilename}.app`,
    "Contents", "Resources", "morrow-rust");
  mkdirSync(resources, { recursive: true });
  copyFileSync(join(targetDir, target, "release", "morrow-mime-decode"), join(resources, "morrow-mime-decode"));
  copyRustStandardLibraryNotices(crate, join(resources, "rust-standard-library"));
};
