"use strict";

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { generateFeatureCatalog } = require("../../scripts/check-boot-path/feature-catalog");
const { parseCargoBuild, copyCrateLicenses } = require("../../scripts/rust-crate-licenses");

const root = path.resolve(__dirname, "../..");
const target = "aarch64-apple-darwin";

function run(command, ...args) {
  return execFileSync(command, args, {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
    stdio: ["ignore", "pipe", "inherit"],
  });
}

function copy(source, destination) {
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.copyFileSync(source, destination);
}

function build(crate, binaries, macos, licenses) {
  const manifest = path.join("rust", crate, "Cargo.toml");
  const shared = ["--locked", "--manifest-path", manifest];
  const output = run("cargo", "build", ...shared, "--release", "--target", target, "--bins", "--message-format=json");
  const { messages, artifacts } = parseCargoBuild(output);
  for (const name of binaries) {
    const binary = artifacts.find(item => item.target.name === name && item.executable);
    const executable = binary?.executable;
    if (!executable) throw new Error(`Cargo did not produce ${name}`);
    copy(executable, path.join(macos, name));
  }
  if (crate === "desktop-macos") {
    const launcher = artifacts.find(item => item.target.name === "morrow-desktop-macos" && item.executable);
    const host = messages.find(item => item.reason === "build-script-executed" && item.package_id === launcher.package_id);
    copy(path.join(host.out_dir, "morrow-webview"), path.join(macos, "morrow-webview"));
  }

  copyCrateLicenses(run, shared, target, artifacts, licenses);
}

if (process.platform !== "darwin" || process.arch !== "arm64" || process.argv.length !== 3 || !process.argv[2].endsWith(".zip")) {
  throw new Error("On macOS ARM64: node rust/desktop-macos/package-dev.js NEW.zip");
}

const destination = path.resolve(process.argv[2]);
if (fs.existsSync(destination)) throw new Error(`Output already exists: ${destination}`);
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-macos-package-"));
try {
  const app = path.join(scratch, "Morrow Mail Rust Dev.app");
  const contents = path.join(app, "Contents");
  const macos = path.join(contents, "MacOS");
  const resources = path.join(contents, "Resources");
  const licenses = path.join(resources, "licenses");
  const assetPaths = [
    "renderer", "shared", "resources", "host/ai-setup.html", "host/ai-setup.js",
    "rust/desktop-fixture/events.js",
    "rust/desktop-fixture/smoke.js", "rust/desktop-fixture/profile/settings.json",
    "rust/desktop-macos/src/preload.js",
  ];
  for (const file of run("git", "ls-files", "-z", "--", ...assetPaths).split("\0").filter(Boolean)) {
    copy(path.join(root, file), path.join(resources, file));
  }
  generateFeatureCatalog(path.join(resources, "renderer/features"), path.join(resources, "renderer/features-catalog.js"));

  for (const file of ["LICENSE", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md"]) {
    copy(path.join(root, file), path.join(licenses, file));
  }
  const sysroot = run("rustc", "--print", "sysroot").trim();
  const rustDocs = path.join(sysroot, "share/doc/rustc");
  const standard = path.join(licenses, "rust-standard-library");
  copy(path.join(rustDocs, "COPYRIGHT-library.html"), path.join(standard, "COPYRIGHT-library.html"));
  fs.cpSync(path.join(rustDocs, "licenses"), path.join(standard, "licenses"), { recursive: true });
  fs.writeFileSync(path.join(licenses, "README.txt"),
    "The repository notices also describe the Electron distribution. The Rust desktop uses native WebKit and bundles the standalone native Rust morrow-mcp-native adapter with its Cargo crate licenses.\n");

  build("desktop-macos", ["morrow-desktop-macos", "morrow-template-list"], macos, licenses);
  build("local-folder-list", ["morrow-local-folder-list"], macos, licenses);
  build("startup-upgrade-fixture", ["morrow-startup-upgrade-fixture"], macos, licenses);
  build("morrow-mcp-native", ["morrow-mcp-native"], macos, licenses);
  fs.writeFileSync(path.join(contents, "Info.plist"), `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.coke1120.morrow-mail.rust-dev</string>
  <key>CFBundleName</key><string>Morrow Mail Rust Dev</string>
  <key>CFBundleExecutable</key><string>morrow-desktop-macos</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>com.coke1120.morrow-mail.local-message</string>
      <key>CFBundleURLSchemes</key>
      <array>
        <string>morrow-message</string>
      </array>
      <key>CFBundleTypeRole</key><string>Viewer</string>
    </dict>
  </array>
  <key>LSUIElement</key><true/>
</dict></plist>
`);
  run("/usr/bin/plutil", "-lint", path.join(contents, "Info.plist"));
  // Sign the nested MCP binary first so the app seal covers it cleanly.
  run("/usr/bin/codesign", "--force", "--sign", "-", path.join(macos, "morrow-mcp-native"));
  run("/usr/bin/codesign", "--force", "--sign", "-", app);
  run("/usr/bin/codesign", "--verify", "--deep", "--strict", app);
  const zip = path.join(scratch, "package.zip");
  run("/usr/bin/ditto", "-c", "-k", "--keepParent", "--rsrc", "--extattr", app, zip);
  fs.copyFileSync(zip, destination, fs.constants.COPYFILE_EXCL);
  console.log(destination);
} finally {
  fs.rmSync(scratch, { recursive: true, force: true });
}
