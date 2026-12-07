"use strict";

const { execFileSync } = require("node:child_process");
const { accessSync, constants } = require("node:fs");
const { copyFile, mkdir } = require("node:fs/promises");
const { join, resolve } = require("node:path");

async function main() {
  const { arch } = process;
  if (process.platform !== "darwin" || !["arm64", "x64"].includes(arch) || process.argv.length !== 2 ||
      (arch === "x64" && execFileSync("/usr/sbin/sysctl", ["-in", "sysctl.proc_translated"], { encoding: "utf8" }).trim() === "1")) {
    throw new Error("Run npm run pack:calendar-rust on native arm64 or x64 macOS without arguments.");
  }

  const projectDir = resolve(__dirname, "..");
  const crate = join(projectDir, "rust", "calendar-dates");
  const target = arch === "arm64" ? "aarch64-apple-darwin" : "x86_64-apple-darwin";
  const targetDir = join(crate, "target");
  const helper = join(targetDir, target, "release", "morrow-calendar-dates");
  execFileSync("cargo", ["build", "--release", "--locked", "--manifest-path", join(crate, "Cargo.toml"),
    "--target", target, "--target-dir", targetDir], { cwd: projectDir, stdio: "inherit" });
  accessSync(helper, constants.X_OK);

  const { Arch, Platform, build } = require("electron-builder");
  process.env.CSC_IDENTITY_AUTO_DISCOVERY = "false";
  await build({
    projectDir,
    targets: Platform.MAC.createTarget(["dir"], Arch[arch]),
    publish: "never",
    config: {
      directories: { output: "dist/calendar-rust" },
      mac: { identity: null },
      extraResources: [{ from: helper, to: "morrow-rust/morrow-calendar-dates" }],
      async afterExtract({ appOutDir, packager }) {
        // Preserve the notices from the exact bundled Electron before macOS packaging removes them.
        const licenses = join(appOutDir, "Electron.app", "Contents", "Resources", "licenses");
        await mkdir(licenses, { recursive: true });
        await copyFile(join(appOutDir, "LICENSE"), join(licenses, "LICENSE.electron.txt"));
        await copyFile(join(appOutDir, "LICENSES.chromium.html"), join(licenses, "LICENSES.chromium.html"));
        packager.config.extraResources = packager.config.extraResources.filter(
          ({ from }) => !from?.startsWith("node_modules/electron/dist/"));
      },
    },
  });
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
