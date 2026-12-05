"use strict";

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { bundle } = require("../../scripts/bundle-mcp");
const { generateFeatureCatalog } = require("../../scripts/check-boot-path/feature-catalog");

const root = path.resolve(__dirname, "../..");
const target = "aarch64-apple-darwin";

function run(command, ...args) {
  return execFileSync(command, args, { cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] });
}

function copy(source, destination) {
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.copyFileSync(source, destination);
}

function build(crate, binaries, macos, licenses) {
  const manifest = path.join("rust", crate, "Cargo.toml");
  const shared = ["--locked", "--manifest-path", manifest];
  const output = run("cargo", "build", ...shared, "--release", "--target", target, "--bins", "--message-format=json");
  const messages = output.trim().split("\n").map(line => JSON.parse(line));
  const artifacts = messages.filter(item => item.reason === "compiler-artifact");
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

  const { packages } = JSON.parse(run("cargo", "metadata", ...shared, "--format-version", "1", "--filter-platform", target));
  const built = new Set(artifacts.map(item => item.package_id));
  for (const item of packages.filter(pkg => pkg.source && built.has(pkg.id))) {
    const source = path.dirname(item.manifest_path);
    const destination = path.join(licenses, `${item.name}-${item.version}`);
    const files = new Set(fs.readdirSync(source).filter(name => /^(license|copying|copyright|notice)/i.test(name)));
    if (item.license_file) files.add(item.license_file);
    if (!files.size || (!item.license && !item.license_file)) throw new Error(`Missing license for ${item.name}`);
    for (const file of files) copy(path.join(source, file), path.join(destination, path.basename(file)));
    fs.writeFileSync(path.join(destination, "package-license.txt"), `${item.name} ${item.version}: ${item.license ?? item.license_file}\n`);
    if (item.name === "libsqlite3-sys") {
      fs.appendFileSync(path.join(destination, "package-license.txt"), "Bundled SQLite core: public domain (https://sqlite.org/copyright.html).\n");
    }
  }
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
    "renderer", "shared", "resources", "rust/desktop-fixture/events.js",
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
    "The repository notices also describe the Electron distribution. The Rust desktop uses native WebKit. The standalone MCP adapter includes its npm license notices.\n");

  build("desktop-macos", ["morrow-desktop-macos", "morrow-template-list"], macos, licenses);
  build("local-folder-list", ["morrow-local-folder-list"], macos, licenses);
  build("startup-upgrade-fixture", ["morrow-startup-upgrade-fixture"], macos, licenses);
  build("mcp-initialize", ["morrow-mcp-initialize"], macos, licenses);
  const mcpAdapter = bundle(path.join(macos, "morrow-mcp.cjs"), { nativeDevelopment: true });
  fs.writeFileSync(path.join(contents, "Info.plist"), `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.coke1120.morrow-mail.rust-dev</string>
  <key>CFBundleName</key><string>Morrow Mail Rust Dev</string>
  <key>CFBundleExecutable</key><string>morrow-desktop-macos</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSUIElement</key><true/>
</dict></plist>
`);
  run("/usr/bin/plutil", "-lint", path.join(contents, "Info.plist"));
  // Sign the adjacent MCP adapter first so the app seal can cover it as nested code.
  run("/usr/bin/codesign", "--sign", "-", mcpAdapter);
  run("/usr/bin/codesign", "--force", "--sign", "-", app);
  run("/usr/bin/codesign", "--verify", "--deep", "--strict", app);
  const zip = path.join(scratch, "package.zip");
  run("/usr/bin/ditto", "-c", "-k", "--keepParent", "--rsrc", "--extattr", app, zip);
  fs.copyFileSync(zip, destination, fs.constants.COPYFILE_EXCL);
  console.log(destination);
} finally {
  fs.rmSync(scratch, { recursive: true, force: true });
}
