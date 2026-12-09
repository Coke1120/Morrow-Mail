"use strict";

const { execFileSync } = require("node:child_process");
const { copyFileSync, mkdirSync, rmSync } = require("node:fs");
const { join, resolve } = require("node:path");
const { parseCargoBuild, copyCrateLicenses, copyRustStandardLibraryNotices } = require("./rust-crate-licenses");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

if (process.platform === "win32") {
  const root = resolve(__dirname, "..");
  const target = "x86_64-pc-windows-msvc";
  const resources = join(root, "resources", "morrow-rust");
  const licenses = join(resources, "crate-licenses");
  const run = (command, ...args) => execFileSync(command, args, {
    cwd: root, encoding: "utf8", stdio: ["inherit", "pipe", "inherit"],
  });

  rmSync(licenses, { recursive: true, force: true });
  for (const name of ["eml-header", "mboxrd-frame", "mbox-scan", "calendar-dates", "mime-decode"]) {
    const crate = join(root, "rust", name);
    const targetDir = resolveTargetDir(root, join("rust", name));
    const helper = `morrow-${name}.exe`;
    const shared = ["--locked", "--manifest-path", join(crate, "Cargo.toml")];
    const output = run("cargo", "build", ...shared, "--release", "--target", target,
      "--target-dir", targetDir, "--message-format=json");
    mkdirSync(resources, { recursive: true });
    copyFileSync(join(targetDir, target, "release", helper), join(resources, helper));
    const { artifacts } = parseCargoBuild(output);
    copyCrateLicenses(run, shared, target, artifacts, licenses);
  }
  copyRustStandardLibraryNotices(root, join(resources, "rust-standard-library"));
}
