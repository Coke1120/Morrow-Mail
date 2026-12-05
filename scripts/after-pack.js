"use strict";

const { execFileSync } = require("node:child_process");
const { copyFileSync, cpSync, existsSync, mkdirSync } = require("node:fs");
const { join, resolve } = require("node:path");
const { Arch } = require("electron-builder");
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
  const notices = join(resources, "rust-standard-library");
  mkdirSync(notices, { recursive: true });
  copyFileSync(join(targetDir, target, "release", "morrow-mime-decode"), join(resources, "morrow-mime-decode"));

  const sysroot = execFileSync("rustc", ["--print", "sysroot"], { encoding: "utf8" }).trim();
  // Rustup and Homebrew install the same notices in different documentation directories.
  const rustDocs = ["rust", "rustc"].map(name => join(sysroot, "share", "doc", name))
    .find(dir => existsSync(join(dir, "COPYRIGHT-library.html")));
  if (!rustDocs) throw new Error("Install Rust standard library documentation to package its notices.");
  copyFileSync(join(rustDocs, "COPYRIGHT-library.html"), join(notices, "COPYRIGHT-library.html"));
  cpSync(join(rustDocs, "licenses"), join(notices, "licenses"), { recursive: true });
};
