"use strict";

const { execFileSync } = require("node:child_process");
const { copyFileSync, cpSync, mkdirSync } = require("node:fs");
const { join, resolve } = require("node:path");

if (process.platform === "win32") {
  const root = resolve(__dirname, "..");
  const crate = join(root, "rust", "eml-header");
  const target = "x86_64-pc-windows-msvc";
  const targetDir = join(crate, "target");
  const helper = "morrow-eml-header.exe";
  const resources = join(root, "resources", "morrow-rust");

  execFileSync("cargo", ["build", "--locked", "--release", "--manifest-path", join(crate, "Cargo.toml"),
    "--target", target, "--target-dir", targetDir], { cwd: root, stdio: "inherit" });
  const sysroot = execFileSync("rustc", ["--print", "sysroot"], { cwd: root, encoding: "utf8" }).trim();
  const rustDocs = join(sysroot, "share", "doc", "rust");
  const notices = join(resources, "rust-standard-library");
  mkdirSync(notices, { recursive: true });
  copyFileSync(join(rustDocs, "COPYRIGHT-library.html"), join(notices, "COPYRIGHT-library.html"));
  cpSync(join(rustDocs, "licenses"), join(notices, "licenses"), { recursive: true });
  copyFileSync(join(targetDir, target, "release", helper), join(resources, helper));
}
