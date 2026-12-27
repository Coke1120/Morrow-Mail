#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const zlib = require("node:zlib");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { copyRustStandardLibraryNotices } = require("./rust-crate-licenses");
const {
  APP_BUNDLE_NAME,
  APP_ID,
  EXECUTABLE_NAME,
  MACOS_CRATES,
  MACOS_TARGET,
  buildBlockmap,
  buildUpdateFeed,
  packNativeMacos,
  parseCliArgs: parseMacosCliArgs,
  stageOptionalGoogleOauth,
} = require("./pack-native-macos");
const {
  INSTALLED_LAUNCHER,
  PORTABLE_NAME,
  PRODUCT_NAME,
  SETUP_NAME,
  UNINSTALL_REG_KEY,
  WEBVIEW2_CLIENT_GUID,
  bakeWindowsCandidateExecutable,
  packNativeWindows,
  parseCliArgs: parseWindowsCliArgs,
} = require("./pack-native-windows");
const { extractZip, verifyBundle } = require("./lib/update-installer");
const { macZipName, verifyManifest, validateArtifact } = require("./lib/update-manifest");

const ROOT = path.resolve(__dirname, "..");
const ROOT_NOTICES = ["LICENSE", "LICENSE-APACHE-2.0", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md"];
const FORBIDDEN_ARTIFACT_NAMES = new Set([
  "node",
  "node.exe",
  "electron",
  "electron.exe",
  "app.asar",
  "Electron Framework",
  "Electron.framework",
  "morrow-mcp.cjs",
  "morrow-mcp-initialize",
  "morrow-mcp-initialize.exe",
]);

function walkTree(dir) {
  const results = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    results.push({ full, name: entry.name, isDir: entry.isDirectory(), isSymlink: entry.isSymbolicLink() });
    if (entry.isDirectory() && !entry.isSymbolicLink()) results.push(...walkTree(full));
  }
  return results;
}

/**
 * Reject any Node/Electron/legacy-MCP remnants inside a staged or extracted package.
 */
function assertZeroNodeOrElectron(rootDir) {
  const entries = walkTree(rootDir);
  for (const item of entries) {
    assert.equal(
      FORBIDDEN_ARTIFACT_NAMES.has(item.name),
      false,
      `Forbidden Node/Electron/legacy artifact found in native package: ${item.full}`,
    );
  }
  return entries.length;
}

/**
 * Validate gzipped blockmap v2 JSON structure and SHA-512 updater feed parity.
 */
function verifyBlockmapAndFeed({ artifactPath, blockmapPath, feedPath, version, primaryName }) {
  const rawBlockmap = zlib.gunzipSync(fs.readFileSync(blockmapPath));
  const blockmap = JSON.parse(rawBlockmap.toString("utf8"));
  assert.equal(blockmap.version, "2", "Blockmap version must be '2'");
  assert.ok(Array.isArray(blockmap.files) && blockmap.files.length === 1, "Blockmap must describe 1 primary file");
  assert.equal(blockmap.files[0].name, primaryName, "Blockmap entry name mismatch");
  assert.ok(blockmap.files[0].checksums.length > 0, "Blockmap checksums must be non-empty");

  const bytes = fs.readFileSync(artifactPath);
  const actualHash = crypto.createHash("sha512").update(bytes).digest("base64");
  const feed = JSON.parse(fs.readFileSync(feedPath, "utf8"));
  assert.equal(feed.version, version, "Updater feed version mismatch");
  assert.equal(feed.path, primaryName, "Updater feed path mismatch");
  assert.equal(feed.sha512, actualHash, "Updater feed top-level sha512 mismatch");
  assert.ok(Array.isArray(feed.files) && feed.files.length === 1, "Updater feed files[] must have 1 entry");
  assert.equal(feed.files[0].url, primaryName, "Updater feed files[0].url mismatch");
  assert.equal(feed.files[0].sha512, actualHash, "Updater feed files[0].sha512 mismatch");
  assert.equal(feed.files[0].size, bytes.length, "Updater feed files[0].size mismatch");
  return { size: bytes.length, sha512: actualHash, chunks: blockmap.files[0].checksums.length };
}

function assertLicensesComplete(licensesDir, crates, targetTriple) {
  for (const file of ROOT_NOTICES) {
    const bundled = path.join(licensesDir, file);
    assert.ok(fs.statSync(bundled, { throwIfNoEntry: false })?.isFile(), `Missing root license file: ${bundled}`);
    assert.deepEqual(fs.readFileSync(bundled), fs.readFileSync(path.join(ROOT, file)), `Drifted notice file: ${file}`);
  }
  const readme = fs.readFileSync(path.join(licensesDir, "README.txt"), "utf8");
  assert.ok(readme.includes("morrow-mcp-native"), "licenses/README.txt must reference morrow-mcp-native");
  assert.doesNotMatch(readme, /\bnpm license notices\b/i, "licenses/README.txt must not claim npm MCP notices");

  const stdlibHtml = path.join(licensesDir, "rust-standard-library", "COPYRIGHT-library.html");
  const stdlibDir = path.join(licensesDir, "rust-standard-library", "licenses");
  assert.ok(fs.statSync(stdlibHtml, { throwIfNoEntry: false })?.isFile(), `Missing ${stdlibHtml}`);
  assert.ok(fs.statSync(stdlibDir, { throwIfNoEntry: false })?.isDirectory() && fs.readdirSync(stdlibDir).length > 0,
    `Missing Rust stdlib license directory: ${stdlibDir}`);

  const noticeDirs = new Set(fs.readdirSync(licensesDir));
  let crateNoticeCount = 0;
  for (const [crate] of crates) {
    const metaRes = spawnCargo([
      "metadata", "--locked", "--manifest-path", path.join(ROOT, "rust", crate, "Cargo.toml"),
      "--format-version", "1", "--filter-platform", targetTriple,
    ], { cwd: ROOT, encoding: "utf8", maxBuffer: 16 * 1024 * 1024 });
    assert.ifError(metaRes.error);
    assert.equal(metaRes.status, 0, metaRes.stderr);
    const metadata = JSON.parse(metaRes.stdout);
    for (const pkg of metadata.packages.filter((item) => item.source)) {
      const dirName = `${pkg.name}-${pkg.version}`;
      if (noticeDirs.has(dirName)) {
        const pkgNotice = path.join(licensesDir, dirName, "package-license.txt");
        assert.ok(fs.statSync(pkgNotice, { throwIfNoEntry: false })?.isFile(), `Missing ${pkgNotice}`);
        crateNoticeCount += 1;
      }
    }
  }
  assert.ok(crateNoticeCount > 0, "Expected external Cargo crate license directories in licenses/");
  return crateNoticeCount;
}

/**
 * Verify Windows NSIS production & portable contracts cross-platform.
 */
async function verifyWindowsContracts(version) {
  const dry = await packNativeWindows({ dryRun: true, version });
  for (const [label, script] of [["production.nsi", dry.productionNsi], ["portable.nsi", dry.portableNsi]]) {
    assert.ok(script.includes(WEBVIEW2_CLIENT_GUID), `${label} must detect WebView2 Evergreen GUID`);
    assert.ok(script.includes("MORROW_SIMULATE_MISSING_WEBVIEW2"), `${label} must support missing-WebView2 simulation`);
    assert.ok(script.includes("MessageBox MB_OK|MB_ICONEXCLAMATION"), `${label} must prompt cleanly when WebView2 is absent`);
    assert.ok(script.includes(INSTALLED_LAUNCHER), `${label} must package ${INSTALLED_LAUNCHER}`);
    assert.ok(script.includes("morrow-mcp-native.exe"), `${label} must package morrow-mcp-native.exe`);
    assert.doesNotMatch(
      script,
      /\b(?:node\.exe|electron\.exe|app\.asar|Electron\.framework|morrow-mcp\.cjs|morrow-mcp-initialize|bundle-mcp)\b/i,
      `${label} must not reference Node/Electron/legacy MCP artifacts`,
    );
  }
  assert.ok(dry.productionNsi.includes(`OutFile "\${OUTPUT_FILE}"`) && dry.productionNsi.includes("Function un.CheckTree"),
    "production.nsi must define un.CheckTree reparse-point guard");
  assert.ok(dry.productionNsi.includes("IntOp $1 $1 & 0x410"),
    "production.nsi un.CheckTree must check FILE_ATTRIBUTE_REPARSE_POINT (0x400) | DIRECTORY (0x10)");
  assert.ok(
    dry.productionNsi.includes('ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "InstallLocation"')
      && dry.productionNsi.includes('${OrIf} $INSTDIR != "$0"')
      && dry.productionNsi.includes('${OrIf} $EXEPATH == "$0\\${UNINSTALLER}"')
      && dry.productionNsi.includes('${OrIf} $0 == "$LOCALAPPDATA"')
      && dry.productionNsi.includes('GetFileAttributesW(w "$INSTDIR")')
      && dry.productionNsi.includes('CopyFileW(w "$EXEPATH", w "$INSTDIR\\${UNINSTALLER}"'),
    "production.nsi must enforce InstallLocation, upgrade reparse-point, and uninstaller restore guards",
  );
  assert.ok(dry.productionNsi.includes(UNINSTALL_REG_KEY), "production.nsi must register standard per-user Uninstall key");
  assert.equal(dry.portableNsi.includes("UninstallString"), false, "portable.nsi must not register Uninstall keys");
  assert.equal(dry.portableNsi.includes("morrow-message"), false, "portable.nsi must not hijack morrow-message protocol");
  assert.ok(
    dry.portableNsi.includes('SetEnvironmentVariableW(w "PORTABLE_EXECUTABLE_FILE", w "$EXEPATH")')
      && dry.portableNsi.includes('SetEnvironmentVariableW(w "PORTABLE_EXECUTABLE_DIR", w "$EXEDIR")'),
    "portable.nsi must export PORTABLE_EXECUTABLE_FILE and PORTABLE_EXECUTABLE_DIR before launching",
  );
  assert.ok(dry.portableNsi.includes("$PLUGINSDIR\\portable"), "portable.nsi must extract into per-run temp directory");

  let peVersionBake = "skipped (resedit not installed)";
  let hasResedit = false;
  try {
    require.resolve("pe-library/cjs");
    require.resolve("resedit/cjs");
    hasResedit = true;
  } catch {}
  if (hasResedit) {
    const PE = await require("pe-library/cjs").load();
    const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-win-pe-bake-"));
    try {
      const dummyExe = path.join(scratch, INSTALLED_LAUNCHER);
      fs.writeFileSync(dummyExe, Buffer.from(PE.NtExecutable.createEmpty(true).generate()));
      await bakeWindowsCandidateExecutable(dummyExe, path.join(ROOT, "build/icon.ico"), {
        version,
        productName: PRODUCT_NAME,
        companyName: "Leo Ho",
        copyright: "Copyright (c) 2026 Leo Ho / HWL-HK",
      });
      peVersionBake = "verified-empty-rt-version";
    } finally {
      fs.rmSync(scratch, { recursive: true, force: true });
    }
  }
  return { setupName: SETUP_NAME, portableName: PORTABLE_NAME, peVersionBake };
}

function runNegativeSelfTests() {
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-gate-a-selftest-"));
  try {
    const poisoned = path.join(scratch, "poisoned");
    fs.mkdirSync(path.join(poisoned, "Contents/MacOS"), { recursive: true });
    fs.writeFileSync(path.join(poisoned, "Contents/MacOS/app.asar"), "bad");
    assert.throws(() => assertZeroNodeOrElectron(poisoned), /Forbidden Node\/Electron\/legacy artifact/);

    const artifact = path.join(scratch, "Morrow-Mail-Setup.exe");
    const blockmap = path.join(scratch, "Morrow-Mail-Setup.exe.blockmap");
    const feed = path.join(scratch, "latest.yml");
    fs.writeFileSync(artifact, Buffer.from("installer-bytes"));
    fs.writeFileSync(blockmap, buildBlockmap(artifact, "Morrow-Mail-Setup.exe"));
    const feedInfo = buildUpdateFeed(artifact, "1.0.0", "Morrow-Mail-Setup.exe");
    fs.writeFileSync(feed, feedInfo.content.replace(feedInfo.sha512, "0".repeat(88)), "utf8");
    assert.throws(
      () => verifyBlockmapAndFeed({
        artifactPath: artifact,
        blockmapPath: blockmap,
        feedPath: feed,
        version: "1.0.0",
        primaryName: "Morrow-Mail-Setup.exe",
      }),
      /sha512 mismatch/,
    );

    // Packager CLI compat (--arm64, --x64, --publish never) and fail-closed OAuth staging.
    assert.deepEqual(
      parseMacosCliArgs(["--arm64", "--publish", "never", "--out-dir", "dist/rust-candidate"]),
      { arch: "arm64", publish: "never", outDir: "dist/rust-candidate" },
    );
    assert.deepEqual(
      parseMacosCliArgs(["--x64", "--publish=never"]),
      { arch: "x64", publish: "never" },
    );
    assert.throws(() => parseMacosCliArgs(["--publish", "always"]), /Unsupported --publish mode/);

    assert.deepEqual(
      parseWindowsCliArgs(["--x64", "--publish", "never", "--out-dir", "dist/rust-candidate"]),
      { arch: "x64", publish: "never", outDir: "dist/rust-candidate" },
    );
    assert.throws(() => parseWindowsCliArgs(["--publish=always"]), /Unsupported --publish mode/);

    const fakeRepo = path.join(scratch, "fake-repo");
    const fakeRes = path.join(scratch, "staged-resources");
    fs.mkdirSync(path.join(fakeRepo, "resources"), { recursive: true });
    assert.equal(stageOptionalGoogleOauth(fakeRepo, fakeRes), false);

    const regularOauth = path.join(fakeRepo, "resources", "google-oauth.json");
    fs.writeFileSync(regularOauth, '{"installed":{"client_id":"syn.apps.googleusercontent.com","client_secret":"syn-sec"}}\n', { mode: 0o600 });
    assert.equal(stageOptionalGoogleOauth(fakeRepo, fakeRes), true);
    assert.ok(fs.statSync(path.join(fakeRes, "resources", "google-oauth.json")).isFile());

    const outsideSecret = path.join(scratch, "outside-oauth.json");
    fs.writeFileSync(outsideSecret, "{}");
    fs.unlinkSync(regularOauth);
    fs.symlinkSync(outsideSecret, regularOauth);
    assert.throws(() => stageOptionalGoogleOauth(fakeRepo, fakeRes), /regular non-symlink file/);

    // Rust stdlib notice fallback & candidate-path regression checks (simulating macos-15 without rust-docs).
    const rustupSysroot = path.join(scratch, "sysroot-rustup");
    const rustupDocs = path.join(rustupSysroot, "share", "doc", "rust");
    fs.mkdirSync(path.join(rustupDocs, "licenses"), { recursive: true });
    fs.writeFileSync(path.join(rustupDocs, "COPYRIGHT-library.html"), "<html>Rust Standard Library Apache 2.0 MIT</html>", "utf8");
    fs.writeFileSync(path.join(rustupDocs, "licenses", "MIT.txt"), "MIT License", "utf8");
    const rustupDest = path.join(scratch, "out-rustup");
    let rustupCalls = 0;
    const rustupRes = copyRustStandardLibraryNotices(ROOT, rustupDest, {
      run: (cmd, args) => {
        if (cmd === "rustc" && args[0] === "--print" && args[1] === "sysroot") return `${rustupSysroot}\n`;
        rustupCalls += 1;
        throw new Error(`Unexpected command: ${cmd}`);
      },
    });
    assert.equal(rustupRes.mode, "toolchain");
    assert.equal(rustupCalls, 0);
    assert.ok(fs.readFileSync(path.join(rustupDest, "COPYRIGHT-library.html"), "utf8").includes("Rust Standard Library"));
    assert.equal(fs.readFileSync(path.join(rustupDest, "licenses", "MIT.txt"), "utf8"), "MIT License");

    const minimalSysroot = path.join(scratch, "sysroot-minimal");
    fs.mkdirSync(minimalSysroot, { recursive: true });
    const minimalDest = path.join(scratch, "out-minimal");
    let addDocsAttempted = 0;
    const minimalRes = copyRustStandardLibraryNotices(ROOT, minimalDest, {
      run: (cmd, args) => {
        if (cmd === "rustc" && args[0] === "--print" && args[1] === "sysroot") return `${minimalSysroot}\n`;
        if (cmd === "rustup" && args[0] === "component" && args[1] === "add" && args[2] === "rust-docs") {
          addDocsAttempted += 1;
          throw new Error("rustup offline in test");
        }
        throw new Error(`Unexpected command: ${cmd}`);
      },
    });
    assert.equal(minimalRes.mode, "fallback");
    assert.equal(addDocsAttempted, 1);
    const fallbackHtml = fs.readFileSync(path.join(minimalDest, "COPYRIGHT-library.html"), "utf8");
    assert.match(fallbackHtml, /Rust Standard Library/);
    assert.match(fallbackHtml, /Apache License, Version 2\.0/);
    assert.match(fallbackHtml, /\bMIT\b/);
    assert.equal(fallbackHtml.includes("Leo Ho"), false, "Rust stdlib fallback notice must not misattribute Leo Ho copyright");
    const fallbackApache = fs.readFileSync(path.join(minimalDest, "licenses", "Apache-2.0.txt"), "utf8");
    const fallbackMit = fs.readFileSync(path.join(minimalDest, "licenses", "MIT.txt"), "utf8");
    assert.match(fallbackApache, /Apache License/);
    assert.ok(!fallbackApache.includes("Apache 2.0-NC"), "Rust stdlib fallback Apache notice must not copy project Apache 2.0-NC LICENSE");
    assert.ok(!fallbackApache.includes("Leo Ho"), "Rust stdlib fallback Apache notice must not misattribute Leo Ho copyright");
    assert.match(fallbackMit, /The Rust Project Developers/);

    const partialSysroot = path.join(scratch, "sysroot-partial");
    const partialDocs = path.join(partialSysroot, "share", "doc", "rust");
    fs.mkdirSync(partialDocs, { recursive: true });
    fs.writeFileSync(path.join(partialDocs, "COPYRIGHT"), "Copyright The Rust Project Developers", "utf8");
    fs.writeFileSync(path.join(partialDocs, "LICENSE-MIT"), "MIT License (Rust)", "utf8");
    const partialDest = path.join(scratch, "out-partial");
    const partialRes = copyRustStandardLibraryNotices(ROOT, partialDest, {
      tryInstallRustDocs: false,
      run: () => `${partialSysroot}\n`,
    });
    assert.equal(partialRes.mode, "fallback");
    assert.deepEqual(partialRes.copiedToolchainFiles.sort(), ["COPYRIGHT", "LICENSE-MIT"]);
    assert.equal(fs.readFileSync(path.join(partialDest, "licenses", "COPYRIGHT"), "utf8"), "Copyright The Rust Project Developers");
    assert.equal(fs.readFileSync(path.join(partialDest, "licenses", "LICENSE-MIT"), "utf8"), "MIT License (Rust)");
    assert.ok(fs.readFileSync(path.join(partialDest, "COPYRIGHT-library.html"), "utf8").includes("COPYRIGHT"));
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

async function verifyMacosGateA(version) {
  const outDir = path.join(ROOT, "dist", "rust-candidate");
  const packed = await packNativeMacos({ outDir, version, testManifest: true });
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-macos-gate-a-"));
  try {
    const zipEntries = execFileSync("/usr/bin/zipinfo", ["-1", packed.zipPath], { encoding: "utf8" })
      .split(/\r?\n/)
      .filter(Boolean);
    for (const entry of zipEntries) {
      assert.equal(
        entry.startsWith("__MACOSX/") || path.posix.basename(entry).startsWith("._"),
        false,
        `Unexpected AppleDouble/resource-fork entry in macOS ZIP: ${entry}`,
      );
    }

    const extractDir = path.join(scratch, "extracted");
    await extractZip(packed.zipPath, extractDir);
    const extractedApp = path.join(extractDir, APP_BUNDLE_NAME);

    await verifyBundle(extractedApp, { version, arch: "arm64", appId: APP_ID });
    execFileSync("/usr/bin/codesign", ["--verify", "--deep", "--strict", "--verbose=2", extractedApp], { stdio: "inherit" });
    const sigRes = spawnSync("/usr/bin/codesign", ["-dv", "--verbose=4", extractedApp], { encoding: "utf8" });
    assert.equal(sigRes.status, 0, `codesign -dv failed: ${sigRes.stderr}`);
    const sigText = `${sigRes.stdout || ""}${sigRes.stderr || ""}`;
    assert.match(sigText, /^Signature=adhoc$/m, "Expected ad-hoc codesign signature");
    assert.match(sigText, /^TeamIdentifier=not set$/m, "Expected no Apple TeamIdentifier");
    assert.ok(fs.statSync(path.join(extractedApp, "Contents/MacOS", EXECUTABLE_NAME)).isFile(), "Missing macOS executable");

    const resourcesDir = path.join(extractedApp, "Contents/Resources");
    for (const relAsset of [
      "renderer/index.html",
      "renderer/features-catalog.js",
      "renderer/motion.bundle.js",
      "renderer/pdf-preview.bundle.js",
      "renderer/vendor/pdfjs/cmaps/LICENSE",
      "renderer/vendor/pdfjs/standard_fonts/LICENSE_FOXIT",
      "renderer/vendor/pdfjs/standard_fonts/LICENSE_LIBERATION",
      "icon.icns",
      "icon.png",
    ]) {
      assert.ok(fs.statSync(path.join(resourcesDir, relAsset), { throwIfNoEntry: false })?.isFile(),
        `Missing bundled macOS resource asset: ${relAsset}`);
    }

    const macosBinDir = path.join(extractedApp, "Contents/MacOS");
    const binaries = fs.readdirSync(macosBinDir).map((name) => path.join(macosBinDir, name));
    for (const bin of binaries) {
      const otool = execFileSync("/usr/bin/otool", ["-L", bin], { encoding: "utf8" });
      const deps = otool.trim().split("\n").slice(1).map((line) => line.trim().split(" (", 1)[0]).filter(Boolean);
      assert.ok(deps.length > 0, `Expected linked system libraries in ${bin}`);
      for (const dep of deps) {
        assert.ok(dep.startsWith("/usr/lib/") || dep.startsWith("/System/Library/"),
          `Non-system dylib dependency in ${bin}: ${dep}`);
      }
    }

    const totalEntries = assertZeroNodeOrElectron(extractedApp);
    const crateNoticeCount = assertLicensesComplete(path.join(extractedApp, "Contents/Resources/licenses"), MACOS_CRATES, MACOS_TARGET);
    const feedCheck = verifyBlockmapAndFeed({
      artifactPath: packed.zipPath,
      blockmapPath: packed.blockmapPath,
      feedPath: packed.feedPath,
      version,
      primaryName: macZipName("arm64"),
    });

    const manifestBytes = fs.readFileSync(path.join(outDir, "signed-update-manifest/update-manifest-macos-arm64.json"));
    const signature = fs.readFileSync(path.join(outDir, "signed-update-manifest/update-manifest-macos-arm64.json.sig"), "utf8");
    const verifiedManifest = verifyManifest(manifestBytes, signature, {
      publicKey: packed.testPublicKeyPem,
      currentVersion: "0.0.0",
      expectedVersion: version,
      platform: "darwin",
      arch: "arm64",
    });
    await validateArtifact(packed.zipPath, verifiedManifest);

    return {
      zipPath: packed.zipPath,
      extractedEntries: totalEntries,
      binariesChecked: binaries.length,
      crateNoticeCount,
      feedChunks: feedCheck.chunks,
      size: feedCheck.size,
      sha512: feedCheck.sha512,
      codesign: "adhoc-strict-verified",
      teamIdentifier: "not set",
    };
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

async function main() {
  const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8"));
  const windowsContracts = await verifyWindowsContracts(pkg.version);
  await assert.rejects(() => packNativeWindows({ dryRun: true, arch: "arm64" }), /only supports --x64/);
  await assert.rejects(() => packNativeMacos({ arch: "x64" }), /only supports --arm64/);
  runNegativeSelfTests();

  let macosResult = null;
  if (process.platform === "darwin" && process.arch === "arm64") {
    macosResult = await verifyMacosGateA(pkg.version);
  }

  console.log(JSON.stringify({
    ok: true,
    version: pkg.version,
    windowsContracts,
    macosGateA: macosResult || "skipped (requires darwin arm64)",
  }, null, 2));
}

if (require.main === module) {
  main().catch((error) => {
    console.error(error);
    process.exitCode = 1;
  });
}

module.exports = {
  assertLicensesComplete,
  assertZeroNodeOrElectron,
  verifyBlockmapAndFeed,
  verifyWindowsContracts,
};
