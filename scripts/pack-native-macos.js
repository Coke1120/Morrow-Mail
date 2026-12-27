#!/usr/bin/env node
"use strict";

const { execFileSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const zlib = require("node:zlib");
const { createManifest } = require("./create-update-manifest");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");
const {
  parseCargoBuild,
  copyCrateLicenses,
  copyRustStandardLibraryNotices,
} = require("./rust-crate-licenses");
const { macZipName, verifyManifest, validateArtifact } = require("./lib/update-manifest");

const ROOT = path.resolve(__dirname, "..");
const DEFAULT_OUT_DIR = path.join(ROOT, "dist");
const MACOS_TARGET = "aarch64-apple-darwin";
const APP_ID = "com.coke1120.morrow-mail";
const PRODUCT_NAME = "Morrow Mail";
const APP_BUNDLE_NAME = `${PRODUCT_NAME}.app`;
const EXECUTABLE_NAME = "morrow-desktop-macos";
const MIN_MACOS_VERSION = "13.0";
const ROOT_NOTICES = ["LICENSE", "LICENSE-APACHE-2.0", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md"];
const BLOCK_SIZE = 64 * 1024;

const MACOS_CRATES = [
  ["desktop-macos", ["morrow-desktop-macos", "morrow-template-list"]],
  ["local-folder-list", ["morrow-local-folder-list"]],
  ["startup-upgrade-fixture", ["morrow-startup-upgrade-fixture"]],
  ["morrow-mcp-native", ["morrow-mcp-native"]],
];

function run(command, ...args) {
  return execFileSync(command, args, {
    cwd: ROOT,
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
    stdio: ["ignore", "pipe", "inherit"],
  });
}

function runCleanDitto(...args) {
  return execFileSync("/usr/bin/ditto", args, {
    cwd: ROOT,
    env: { ...process.env, COPYFILE_DISABLE: "1" },
    encoding: "utf8",
    stdio: ["ignore", "pipe", "inherit"],
  });
}

function copyFile(source, destination) {
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.copyFileSync(source, destination);
}

const MAX_GOOGLE_OAUTH_BYTES = 64 * 1024;

/**
 * Stage an untracked regular `resources/google-oauth.json` into the bundled resources directory
 * when present. Fails closed on symlinks/non-regular files and never prints file contents.
 */
function stageOptionalGoogleOauth(rootDir, resourcesDir) {
  const oauthSrc = path.join(rootDir, "resources", "google-oauth.json");
  const stat = fs.lstatSync(oauthSrc, { throwIfNoEntry: false });
  if (!stat) return false;
  if (!stat.isFile() || stat.isSymbolicLink()) {
    throw new Error("resources/google-oauth.json must be a regular non-symlink file");
  }
  if (stat.size > MAX_GOOGLE_OAUTH_BYTES) {
    throw new Error("resources/google-oauth.json exceeds 64 KiB limit");
  }
  copyFile(oauthSrc, path.join(resourcesDir, "resources", "google-oauth.json"));
  return true;
}

function validatePublishOption(value) {
  if (value !== "never") {
    throw new Error(`Unsupported --publish mode: ${value} (only 'never' is supported)`);
  }
  return value;
}

/**
 * Build an electron-builder v2 gzipped blockmap buffer for a release artifact.
 */
function buildBlockmap(filePath, entryName = path.basename(filePath)) {
  const bytes = fs.readFileSync(filePath);
  const checksums = [];
  const sizes = [];
  for (let offset = 0; offset < bytes.length; offset += BLOCK_SIZE) {
    const slice = bytes.subarray(offset, Math.min(bytes.length, offset + BLOCK_SIZE));
    checksums.push(crypto.createHash("sha256").update(slice).digest("base64"));
    sizes.push(slice.length);
  }
  const payload = JSON.stringify({
    version: "2",
    files: [{ name: entryName, offset: 0, checksums, sizes }],
  });
  return zlib.gzipSync(Buffer.from(payload, "utf8"));
}

/**
 * Compute SHA-512 base64 digest and byte size, and format a JSON-compatible updater feed.
 */
function buildUpdateFeed(filePath, version, primaryName = path.basename(filePath)) {
  const bytes = fs.readFileSync(filePath);
  const sha512 = crypto.createHash("sha512").update(bytes).digest("base64");
  const size = bytes.length;
  const feed = {
    version,
    files: [{ url: primaryName, sha512, size }],
    path: primaryName,
    sha512,
    releaseDate: new Date().toISOString(),
  };
  return {
    sha512,
    size,
    feed,
    content: `${JSON.stringify(feed, null, 2)}\n`,
  };
}

function buildInfoPlist(version) {
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>${APP_ID}</string>
  <key>CFBundleName</key>
  <string>${PRODUCT_NAME}</string>
  <key>CFBundleDisplayName</key>
  <string>${PRODUCT_NAME}</string>
  <key>CFBundleExecutable</key>
  <string>${EXECUTABLE_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${version}</string>
  <key>CFBundleVersion</key>
  <string>${version}</string>
  <key>CFBundleIconFile</key>
  <string>icon.icns</string>
  <key>LSMinimumSystemVersion</key>
  <string>${MIN_MACOS_VERSION}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.productivity</string>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key>
      <string>com.coke1120.morrow-mail.local-message</string>
      <key>CFBundleURLSchemes</key>
      <array>
        <string>morrow-message</string>
      </array>
      <key>CFBundleTypeRole</key>
      <string>Viewer</string>
    </dict>
  </array>
</dict>
</plist>
`;
}

function stageBundleResources(resources, licenses) {
  const assetPaths = [
    "renderer",
    "shared",
    "resources",
    "rust/desktop-fixture/events.js",
    "rust/desktop-fixture/smoke.js",
    "rust/desktop-fixture/writer-smoke.js",
    "rust/desktop-fixture/profile/settings.json",
    "rust/desktop-macos/src/preload.js",
    "rust/desktop-macos/src/live-smoke.js",
  ];
  for (const file of run("git", "ls-files", "-z", "--", ...assetPaths).split("\0").filter(Boolean)) {
    if (path.basename(file) === ".gitkeep") continue;
    copyFile(path.join(ROOT, file), path.join(resources, file));
  }
  stageOptionalGoogleOauth(ROOT, resources);
  generateFeatureCatalog(
    path.join(resources, "renderer/features"),
    path.join(resources, "renderer/features-catalog.js"),
  );
  copyFile(path.join(ROOT, "build/icon.icns"), path.join(resources, "icon.icns"));
  copyFile(path.join(ROOT, "build/icon.png"), path.join(resources, "icon.png"));

  for (const file of ROOT_NOTICES) {
    copyFile(path.join(ROOT, file), path.join(licenses, file));
  }
  copyRustStandardLibraryNotices(ROOT, path.join(licenses, "rust-standard-library"));
  fs.writeFileSync(
    path.join(licenses, "README.txt"),
    "The repository notices also describe the Electron distribution. This native Rust build uses WebKit and bundles the standalone morrow-mcp-native adapter with its Cargo crate licenses.\n",
  );
}

function buildMacosCrates(macos, licenses) {
  const builtExecutables = [];
  for (const [crate, binaries] of MACOS_CRATES) {
    const manifest = path.join("rust", crate, "Cargo.toml");
    const shared = ["--locked", "--manifest-path", manifest];
    const output = run("cargo", "build", ...shared, "--release", "--target", MACOS_TARGET, "--bins", "--message-format=json");
    const { messages, artifacts } = parseCargoBuild(output);
    for (const name of binaries) {
      const binary = artifacts.find((item) => item.target.name === name && item.executable);
      if (!binary?.executable) throw new Error(`Cargo did not produce ${name}`);
      const dest = path.join(macos, name);
      copyFile(binary.executable, dest);
      builtExecutables.push(dest);
    }
    if (crate === "desktop-macos") {
      const launcher = artifacts.find((item) => item.target.name === EXECUTABLE_NAME && item.executable);
      const host = messages.find((item) => item.reason === "build-script-executed" && item.package_id === launcher.package_id);
      if (!host?.out_dir) throw new Error("Missing build-script out_dir for morrow-webview");
      const webviewDest = path.join(macos, "morrow-webview");
      copyFile(path.join(host.out_dir, "morrow-webview"), webviewDest);
      builtExecutables.push(webviewDest);
    }
    copyCrateLicenses(run, shared, MACOS_TARGET, artifacts, licenses);
  }
  return builtExecutables;
}

/**
 * Package a native ARM64 macOS candidate .app, ZIP, blockmap, latest-mac.yml,
 * and optional Ed25519 update manifest into outDir.
 */
async function packNativeMacos(options = {}) {
  if (options.arch && options.arch !== "arm64") {
    throw new Error(`pack-native-macos.js only supports --arm64 (aarch64-apple-darwin), got: ${options.arch}`);
  }
  if (options.publish !== undefined) {
    validatePublishOption(options.publish);
  }
  if (process.platform !== "darwin" || process.arch !== "arm64") {
    throw new Error("pack-native-macos.js requires native macOS ARM64");
  }
  const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8"));
  const version = options.version || pkg.version;
  const outDir = path.resolve(options.outDir || DEFAULT_OUT_DIR);
  const keepApp = options.keepApp !== false;
  const zipName = macZipName("arm64");
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-native-macos-"));

  try {
    const app = path.join(scratch, APP_BUNDLE_NAME);
    const contents = path.join(app, "Contents");
    const macos = path.join(contents, "MacOS");
    const resources = path.join(contents, "Resources");
    const licenses = path.join(resources, "licenses");
    fs.mkdirSync(macos, { recursive: true });
    fs.mkdirSync(licenses, { recursive: true });

    stageBundleResources(resources, licenses);
    const binaries = buildMacosCrates(macos, licenses);

    const plistPath = path.join(contents, "Info.plist");
    fs.writeFileSync(plistPath, buildInfoPlist(version), "utf8");
    run("/usr/bin/plutil", "-lint", plistPath);

    // Strip extended attributes/AppleDouble metadata before sealing with ad-hoc codesign.
    run("/usr/bin/xattr", "-cr", app);

    // Sign nested binaries inside-out before sealing the outer .app bundle.
    for (const binPath of binaries) {
      if (path.basename(binPath) === EXECUTABLE_NAME) continue;
      run("/usr/bin/codesign", "--force", "--sign", "-", binPath);
    }
    run("/usr/bin/codesign", "--force", "--sign", "-", path.join(macos, EXECUTABLE_NAME));
    run("/usr/bin/codesign", "--force", "--sign", "-", app);
    run("/usr/bin/codesign", "--verify", "--deep", "--strict", "--verbose=2", app);

    const scratchZip = path.join(scratch, zipName);
    runCleanDitto("-c", "-k", "--keepParent", "--norsrc", "--noextattr", app, scratchZip);

    fs.mkdirSync(outDir, { recursive: true });
    const zipPath = path.join(outDir, zipName);
    const blockmapPath = path.join(outDir, `${zipName}.blockmap`);
    const feedPath = path.join(outDir, "latest-mac.yml");
    fs.copyFileSync(scratchZip, zipPath);
    fs.writeFileSync(blockmapPath, buildBlockmap(zipPath, zipName));
    const feedInfo = buildUpdateFeed(zipPath, version, zipName);
    fs.writeFileSync(feedPath, feedInfo.content, "utf8");

    let appOutPath = null;
    if (keepApp) {
      const macAppDir = path.join(outDir, "mac-arm64");
      appOutPath = path.join(macAppDir, APP_BUNDLE_NAME);
      fs.rmSync(appOutPath, { recursive: true, force: true });
      fs.mkdirSync(macAppDir, { recursive: true });
      runCleanDitto("-x", "-k", "--norsrc", "--noextattr", zipPath, macAppDir);
      run("/usr/bin/codesign", "--verify", "--deep", "--strict", "--verbose=2", appOutPath);
    }

    let manifest = null;
    let testPublicKeyPem = null;
    if (options.privateKeyPath || options.publicKeyPath || options.testManifest) {
      let privateKey;
      let publicKey;
      if (options.privateKeyPath && options.publicKeyPath) {
        privateKey = fs.readFileSync(options.privateKeyPath);
        publicKey = fs.readFileSync(options.publicKeyPath);
      } else if (options.testManifest) {
        const pair = crypto.generateKeyPairSync("ed25519");
        publicKey = pair.publicKey.export({ type: "spki", format: "pem" });
        privateKey = pair.privateKey.export({ type: "pkcs8", format: "pem" });
        testPublicKeyPem = publicKey;
      } else {
        throw new Error("Both --private-key and --public-key must be supplied together");
      }
      const manifestDir = path.join(outDir, "signed-update-manifest");
      fs.rmSync(manifestDir, { recursive: true, force: true });
      try {
        manifest = await createManifest({
          artifact: zipPath,
          version,
          privateKey,
          publicKey,
          outputDir: manifestDir,
        });
      } finally {
        if (Buffer.isBuffer(privateKey)) privateKey.fill(0);
      }
      const manifestBytes = fs.readFileSync(path.join(manifestDir, "update-manifest-macos-arm64.json"));
      const sig = fs.readFileSync(path.join(manifestDir, "update-manifest-macos-arm64.json.sig"), "utf8");
      verifyManifest(manifestBytes, sig, {
        publicKey,
        currentVersion: "0.0.0",
        expectedVersion: version,
        platform: "darwin",
        arch: "arm64",
      });
      await validateArtifact(zipPath, manifest);
    }

    return {
      outDir,
      appOutPath,
      zipPath,
      blockmapPath,
      feedPath,
      version,
      size: feedInfo.size,
      sha512: feedInfo.sha512,
      manifest,
      testPublicKeyPem,
    };
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

function parseCliArgs(argv) {
  const opts = {};
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--test-manifest") {
      opts.testManifest = true;
    } else if (arg === "--no-keep-app") {
      opts.keepApp = false;
    } else if (arg === "--arm64") {
      opts.arch = "arm64";
    } else if (arg === "--x64") {
      opts.arch = "x64";
    } else if (arg === "--publish" && argv[i + 1]) {
      opts.publish = validatePublishOption(argv[++i]);
    } else if (arg.startsWith("--publish=")) {
      opts.publish = validatePublishOption(arg.slice("--publish=".length));
    } else if (arg === "--out-dir" && argv[i + 1]) {
      opts.outDir = argv[++i];
    } else if (arg.startsWith("--out-dir=")) {
      opts.outDir = arg.slice("--out-dir=".length);
    } else if (arg === "--private-key" && argv[i + 1]) {
      opts.privateKeyPath = argv[++i];
    } else if (arg === "--public-key" && argv[i + 1]) {
      opts.publicKeyPath = argv[++i];
    } else if (arg === "--version" && argv[i + 1]) {
      opts.version = argv[++i];
    } else if (arg.startsWith("--version=")) {
      opts.version = arg.slice("--version=".length);
    } else {
      throw new Error("Usage: node scripts/pack-native-macos.js [--arm64] [--publish never] [--out-dir DIR] [--test-manifest] [--private-key PATH --public-key PATH] [--no-keep-app]");
    }
  }
  return opts;
}

if (require.main === module) {
  packNativeMacos(parseCliArgs(process.argv.slice(2)))
    .then((res) => {
      console.log(JSON.stringify({
        ok: true,
        version: res.version,
        zipPath: res.zipPath,
        appOutPath: res.appOutPath,
        feedPath: res.feedPath,
        blockmapPath: res.blockmapPath,
        size: res.size,
        sha512: res.sha512,
        signedManifest: Boolean(res.manifest),
      }, null, 2));
    })
    .catch((error) => {
      console.error(error?.message || String(error));
      process.exitCode = 1;
    });
}

module.exports = {
  APP_BUNDLE_NAME,
  APP_ID,
  EXECUTABLE_NAME,
  MACOS_CRATES,
  MACOS_TARGET,
  PRODUCT_NAME,
  buildBlockmap,
  buildInfoPlist,
  buildUpdateFeed,
  packNativeMacos,
  parseCliArgs,
  stageOptionalGoogleOauth,
  validatePublishOption,
};
