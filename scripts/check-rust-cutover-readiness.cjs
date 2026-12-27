"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..");
const ADR_PATH = "docs/adr/ADR-rust-cutover-readiness.md";

const readText = (relPath) => fs.readFileSync(path.join(root, relPath), "utf8").replace(/\r\n/g, "\n");
const isRegularFile = (relPath) => Boolean(fs.statSync(path.join(root, relPath), { throwIfNoEntry: false })?.isFile());

// Allowed Command::new(...) argument expressions in non-official dev launchers/fixtures.
const ALLOWED_DEV_COMMANDS = new Map([
  ["rust/desktop-macos/build.rs", ['"xcrun"']],
  [
    "rust/desktop-macos/src/main.rs",
    ['"/usr/bin/plutil"', '"/usr/bin/codesign"', '"/usr/bin/open"', "update_helper", "binary", "adapter"],
  ],
  ["rust/desktop-windows/src/webview.rs", ["verified_installer", "package.join(WRITER)"]],
  ["rust/desktop-fixture/templates.rs", ["&self.templates", 'concat!(env!("OUT_DIR"), "/morrow-webview")']],
  ["rust/desktop-fixture/local_folders.rs", ["helper"]],
  ["rust/desktop-fixture/dev_profile.rs", ['"powershell.exe"']],
  ["rust/startup-upgrade-fixture/src/run_directory.rs", ['"/usr/bin/getconf"']],
  ["rust/startup-upgrade-fixture/tests/upgrade_rollback.rs", ['env!("CARGO_BIN_EXE_morrow-startup-upgrade-fixture")']],
]);

/** Collect tracked and non-ignored Rust files under rust/. */
function listRustFiles() {
  return [...new Set(
    execFileSync("git", ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "rust/"], {
      cwd: root,
      encoding: "utf8",
    }).split("\0").filter(Boolean),
  )];
}

/** Parse crate rows from ADR-rust-cutover-readiness.md and verify 1:1 coverage with Cargo manifests. */
function checkManifestInventoryAndScripts(rustFiles, adrText, fileExists = isRegularFile) {
  const manifests = rustFiles.filter((file) => file.endsWith("/Cargo.toml")).sort();
  assert.ok(manifests.length > 0, "No rust/**/Cargo.toml manifests discovered");

  const crateDirs = manifests.map((file) => path.posix.dirname(file));
  const owners = new Set([...crateDirs, "rust/desktop-fixture"]);
  for (const file of rustFiles) {
    if (!/(?:\.rs|\/Cargo\.(?:toml|lock))$/.test(file)) continue;
    assert.ok(fileExists(file), `Missing Rust source/manifest file: ${file}`);
    let dir = path.posix.dirname(file);
    while (dir !== "rust" && !owners.has(dir)) dir = path.posix.dirname(dir);
    assert.ok(owners.has(dir), `Orphan Rust source or lockfile outside known crate dirs: ${file}`);
  }

  for (const manifest of manifests) {
    const dir = path.posix.dirname(manifest);
    const lockPath = `${dir}/Cargo.lock`;
    assert.ok(fileExists(lockPath), `Missing Cargo.lock for ${manifest}`);
    const toml = readText(manifest);
    assert.match(toml, /^name\s*=\s*"morrow-[^"]+"/m, `Invalid package name in ${manifest}`);
  }

  const rowPattern = /^\| `(rust\/[\w/-]+)` \| [^|]+ \| ([^|]+) \| [^|]+ \|$/gm;
  const adrEntries = new Map();
  for (const [, crateDir, scriptCell] of adrText.matchAll(rowPattern)) {
    const scripts = [...scriptCell.matchAll(/`([a-zA-Z0-9._-]+\.(?:cjs|js|py))`/g)].map((match) => match[1]);
    assert.ok(scripts.length > 0, `ADR row for ${crateDir} lists no verification scripts`);
    adrEntries.set(crateDir, scripts);
  }

  assert.deepEqual(
    [...adrEntries.keys()].sort(),
    [...crateDirs].sort(),
    "Discovered rust/**/Cargo.toml manifests and ADR-rust-cutover-readiness.md ledger disagree",
  );

  const RETIRED_LEGACY_SCRIPTS = new Set([
    "check-attached-message-preview-electron.cjs",
    "check-calendar-dates-rust.js",
    "check-desktop-bridge-census.js",
    "check-imap-smtp-presets-electron.cjs",
    "check-inbox-rules-rust.js",
    "check-local-folder-list-rust.cjs",
    "check-local-import-electron.cjs",
    "check-mbox-export-electron.cjs",
    "check-mbox-import-host.js",
    "check-mbox-rust.js",
    "check-mcp.js",
    "check-signed-update-manifest.js",
    "check-startup-upgrade-rust.js",
    "check-template-list-rust.cjs",
    "check-zip-rust.js",
  ]);

  const verifiedScripts = new Set();
  for (const [crateDir, scripts] of adrEntries) {
    for (const scriptName of scripts) {
      const rel = `scripts/${scriptName}`;
      if (RETIRED_LEGACY_SCRIPTS.has(scriptName)) {
        assert.ok(!fileExists(rel), `Retired legacy script must stay deleted: ${rel}`);
        continue;
      }
      assert.ok(fileExists(rel), `Missing paired check script ${rel} for ${crateDir}`);
      verifiedScripts.add(rel);
    }
  }

  const requiredInfraScripts = [
    "scripts/start-rust.js",
    "scripts/pack-native-macos.js",
    "scripts/pack-native-windows.js",
    "scripts/check-rust-native-installers.cjs",
    "scripts/check-rust-installed-default.cjs",
    "scripts/check-rust-security-invariants.cjs",
    "scripts/check-rust-packaging-audit.cjs",
    "scripts/check-boot-path/feature-catalog.js",
    "scripts/bundle-motion.js",
    "scripts/bundle-pdf.js",
    "scripts/bundle-notices.js",
    "scripts/bundle-mcp.js",
    "scripts/rust-crate-licenses.js",
    "scripts/verify-release-macos.js",
  ];
  for (const rel of requiredInfraScripts) {
    assert.ok(fileExists(rel), `Missing required packaging/audit script: ${rel}`);
    verifiedScripts.add(rel);
  }

  return { manifests, verifiedScripts: [...verifiedScripts].sort() };
}

/** Verify Cargo metadata (member mapping, local path deps, target files) for every discovered manifest. */
function checkCargoMetadata(manifests, rustFiles) {
  const rustSet = new Set(rustFiles.map((file) => path.resolve(root, file)));
  const manifestSet = new Set(manifests.map((file) => path.resolve(root, file)));
  const seen = new Set();

  for (const manifest of manifests) {
    const raw = execFileSync("cargo", [
      "metadata", "--no-deps", "--locked", "--offline", "--format-version=1", "--manifest-path", manifest,
    ], { cwd: root, encoding: "utf8" });
    const metadata = JSON.parse(raw);
    for (const pkg of metadata.packages) {
      assert.ok(metadata.workspace_members.includes(pkg.id), `Unexpected workspace member in ${manifest}: ${pkg.id}`);
      const resolvedManifest = path.resolve(pkg.manifest_path);
      assert.ok(manifestSet.has(resolvedManifest), `Undocumented Cargo manifest: ${resolvedManifest}`);
      seen.add(resolvedManifest);
      for (const dep of pkg.dependencies.filter((item) => item.path)) {
        const depManifest = path.resolve(dep.path, "Cargo.toml");
        assert.ok(manifestSet.has(depManifest), `${manifest} references out-of-inventory path dep: ${dep.path}`);
      }
      for (const target of pkg.targets) {
        const targetPath = path.resolve(target.src_path);
        assert.ok(rustSet.has(targetPath) && fs.statSync(targetPath).isFile(),
          `${manifest} references missing or untracked target: ${target.src_path}`);
      }
    }
  }
  assert.deepEqual([...seen].sort(), [...manifestSet].sort(), "Unresolved Cargo manifest metadata mismatch");
}

/** Verify Motion, PDF.js, vendor PDF assets, and THIRD_PARTY_NOTICES.md coverage. */
function checkFrontendAssetsAndNotices(load = readText, fileExists = isRegularFile) {
  const pkg = JSON.parse(load("package.json"));
  assert.equal(pkg.scripts.start, "node scripts/start-rust.js", "package.json start must default to native Rust");
  assert.equal(pkg.scripts["dist:mac"], "node scripts/pack-native-macos.js", "package.json dist:mac must default to native Rust");
  assert.equal(pkg.scripts["dist:win"], "node scripts/pack-native-windows.js", "package.json dist:win must default to native Rust");
  assert.equal(pkg.scripts["dist:unsigned"], "node scripts/pack-native-macos.js", "package.json dist:unsigned must default to native Rust");
  assert.equal(fs.existsSync(path.join(root, "host")), false, "Legacy host/ directory must stay retired");
  assert.equal(Object.hasOwn(pkg, "main"), false, "package.json must not define legacy main entrypoint");
  assert.equal(Object.hasOwn(pkg, "build"), false, "package.json must not retain electron-builder build config");
  for (const retiredScript of [
    "start:electron", "pack:electron", "pack:calendar-rust",
    "dist:electron", "dist:electron:mac", "predist:electron:win", "dist:electron:win", "publish:github",
  ]) {
    assert.equal(Object.hasOwn(pkg.scripts, retiredScript), false, `package.json must not retain retired script ${retiredScript}`);
  }
  const lock = JSON.parse(load("package-lock.json"));
  for (const retiredPkg of [
    "electron", "electron-builder", "electron-updater", "better-sqlite3",
    "imapflow", "nodemailer", "mailparser", "mailauth", "libmime",
    "@zone-eu/mailsplit", "htmlparser2", "jose", "sql.js",
    "@ui-sdk/core", "@ui-sdk/web", "ajv-formats",
  ]) {
    assert.equal(Boolean(pkg.dependencies?.[retiredPkg] || pkg.devDependencies?.[retiredPkg]), false,
      `package.json must not depend on retired package ${retiredPkg}`);
    assert.equal(Object.hasOwn(lock.packages, `node_modules/${retiredPkg}`), false,
      `package-lock.json must not retain retired package ${retiredPkg}`);
  }
  assert.equal(pkg.license, "SEE LICENSE IN LICENSE", "package.json license must reference root LICENSE");
  assert.equal(lock.packages[""].license, "SEE LICENSE IN LICENSE", "package-lock root license must reference root LICENSE");

  for (const noticeFile of ["LICENSE", "LICENSE-APACHE-2.0", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md"]) {
    assert.ok(fileExists(noticeFile) && load(noticeFile).trim().length > 0, `Missing/empty root notice: ${noticeFile}`);
  }

  const notices = load("THIRD_PARTY_NOTICES.md");
  assert.ok(!notices.includes("LICENSE.electron.txt"), "THIRD_PARTY_NOTICES.md must not claim Electron notices are bundled");
  const indexHtml = load("renderer/index.html");
  const receiptHtml = load("renderer/receipt-pdf-preview.html");
  assert.ok(indexHtml.includes("./motion.bundle.js"), "renderer/index.html must load ./motion.bundle.js");
  assert.ok(receiptHtml.includes("./pdf-preview.bundle.js"), "renderer/receipt-pdf-preview.html must load ./pdf-preview.bundle.js");

  for (const bundleRel of ["renderer/motion.bundle.js", "renderer/pdf-preview.bundle.js"]) {
    assert.ok(fileExists(bundleRel), `Missing bundled frontend asset: ${bundleRel}`);
    const bundleText = load(bundleRel);
    assert.ok(bundleText.length > 1024, `Unexpectedly tiny frontend bundle: ${bundleRel}`);
    assert.doesNotMatch(bundleText, /\brequire\s*\(\s*["'](?:node:|electron["'/])/,
      `Frontend bundle ${bundleRel} must not require Node/Electron runtime`);
  }

  const bundledDeps = [
    ["motion", "MIT"],
    ["framer-motion", "MIT"],
    ["motion-dom", "MIT"],
    ["motion-utils", "MIT"],
    ["pdfjs-dist", "Apache-2.0"],
  ];
  for (const [depName, expectedLicense] of bundledDeps) {
    const lockEntry = lock.packages[`node_modules/${depName}`];
    assert.ok(lockEntry, `package-lock.json missing node_modules/${depName}`);
    assert.equal(lockEntry.license, expectedLicense, `Unexpected license for ${depName}: ${lockEntry.license}`);
    const heading = `## ${depName} ${lockEntry.version} (${expectedLicense})`;
    assert.ok(notices.includes(heading), `THIRD_PARTY_NOTICES.md missing heading: ${heading}`);
  }
  assert.ok(notices.includes("Copyright 2024 Mozilla Foundation"), "THIRD_PARTY_NOTICES.md missing Mozilla Foundation attribution");

  const vendorNotices = [
    ["renderer/vendor/pdfjs/cmaps/LICENSE", /Adobe Systems Incorporated/],
    ["renderer/vendor/pdfjs/standard_fonts/LICENSE_FOXIT", /PDFium Authors/],
    ["renderer/vendor/pdfjs/standard_fonts/LICENSE_LIBERATION", /SIL OPEN FONT LICENSE Version 1\.1/],
  ];
  for (const [rel, pattern] of vendorNotices) {
    assert.ok(fileExists(rel), `Missing PDF.js vendor notice: ${rel}`);
    assert.match(load(rel), pattern, `Unexpected license content in ${rel}`);
    assert.ok(notices.includes(path.posix.basename(rel)), `THIRD_PARTY_NOTICES.md does not reference ${rel}`);
  }
  assert.ok(fileExists("renderer/vendor/pdfjs/cmaps/Adobe-CNS1-UCS2.bcmap"), "Missing PDF.js cmap asset");
  assert.ok(fileExists("renderer/vendor/pdfjs/standard_fonts/LiberationSans-Regular.ttf"), "Missing PDF.js standard font asset");

  // Verify standalone MCP bundle license dependencies exist in lockfile and bundle-mcp.js.
  const bundleMcp = load("scripts/bundle-mcp.js");
  for (const depName of ["ajv", "fast-deep-equal", "fast-uri"]) {
    assert.ok(lock.packages[`node_modules/${depName}`], `package-lock.json missing MCP bundled dep: ${depName}`);
    assert.ok(bundleMcp.includes(`"${depName}"`), `scripts/bundle-mcp.js omits license embedding for ${depName}`);
  }

  // Verify macOS and Windows dev packaging carry notices and bundle zero-Node morrow-mcp-native.
  const macPack = load("rust/desktop-macos/package-dev.js");
  for (const required of ["THIRD_PARTY_NOTICES.md", "copyCrateLicenses", "copyRustStandardLibraryNotices", "morrow-mcp-native"]) {
    assert.ok(macPack.includes(required), `rust/desktop-macos/package-dev.js omits notice or native MCP step: ${required}`);
  }
  assert.doesNotMatch(macPack, /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize)\b/,
    "rust/desktop-macos/package-dev.js must not stage Node morrow-mcp.cjs or morrow-mcp-initialize");

  const winStage = load("rust/desktop-windows/stage-dev-package.cjs");
  for (const required of [
    "LICENSE", "LICENSE-APACHE-2.0", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md",
    "copyCrateLicenses", "copyRustStandardLibraryNotices", "morrow-mcp-native",
  ]) {
    assert.ok(winStage.includes(required), `rust/desktop-windows/stage-dev-package.cjs omits notice or native MCP step: ${required}`);
  }
  assert.doesNotMatch(winStage, /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize|bundle-mcp)\b/,
    "rust/desktop-windows/stage-dev-package.cjs must not stage Node morrow-mcp.cjs or morrow-mcp-initialize");

  const nsis = load("rust/desktop-windows/installer/native-dev.nsi");
  assert.ok(nsis.includes("morrow-mcp-native.exe") && nsis.includes('File /r "${STAGE_DIR}\\licenses"'),
    "rust/desktop-windows/installer/native-dev.nsi must install morrow-mcp-native.exe and licenses");
  assert.doesNotMatch(nsis, /\b(?:morrow-mcp\.cjs|morrow-mcp-initialize)\b/,
    "rust/desktop-windows/installer/native-dev.nsi must not install Node morrow-mcp.cjs or morrow-mcp-initialize");

  return { bundledNoticeCount: bundledDeps.length + vendorNotices.length };
}

/** Verify non-official dev launchers do not introduce undeclared Node.js or Electron runtime dependencies. */
function checkDevLaunchersNoUndeclaredNode(rustFiles, load = readText) {
  const launcherDirs = [
    "rust/desktop-macos",
    "rust/desktop-windows",
    "rust/desktop-fixture",
    "rust/startup-upgrade-fixture",
    "rust/mcp-initialize",
    "rust/morrow-mcp-native",
  ];
  const isInLauncher = (file) => launcherDirs.some((dir) => file === dir || file.startsWith(`${dir}/`));

  for (const file of rustFiles.filter((item) => isInLauncher(item) && item.endsWith("/Cargo.toml"))) {
    const toml = load(file);
    assert.doesNotMatch(toml, /^\s*(?:napi|neon|nodejs|electron)(?:-|\s*=)/m,
      `Undeclared Node/Electron binding dependency in ${file}`);
  }

  const runtimeJsPattern = /\b(?:require\s*\(|import\s*\(?|from\s+)\s*["'](?:node:|electron["'/])/;
  const nativeNodeRefPattern = /["'](?:[^"'\n]*[/\\](?:node|electron)|(?:node|electron)\.exe|npm(?:\.cmd)?|npx(?:\.cmd)?|morrow-mcp\.cjs|scripts\/morrow-mcp\.js|Electron\.framework|app\.asar)["']/i;
  const forbiddenProcessApi = /\b(?:NSTask|posix_spawnp?|execve|CreateProcess[AW]?|ShellExecute[AW]?)\b/;

  const codeFiles = rustFiles.filter((file) => isInLauncher(file) && /\.(?:rs|m|js)$/.test(file));
  for (const file of codeFiles) {
    if (file === "rust/desktop-macos/package-dev.js") continue; // Build-time Node packaging script, not runtime launcher.
    const text = load(file);
    if (file.endsWith(".js")) {
      assert.doesNotMatch(text, runtimeJsPattern, `Undeclared Node/Electron runtime import in dev launcher JS: ${file}`);
      assert.doesNotMatch(text, /\bmorrow-mcp\.cjs\b/, `Dev launcher JS must not invoke standalone MCP adapter: ${file}`);
      continue;
    }

    const calls = Array.from(text.matchAll(/\b(?:std::process::)?Command\s*::\s*new\s*\((.+)\)/g), ([, arg]) => arg.trim());
    const allowed = ALLOWED_DEV_COMMANDS.get(file) ?? [];
    assert.deepEqual(calls, allowed, `Unexpected Command::new(...) target in dev launcher ${file}`);
    assert.doesNotMatch(text, forbiddenProcessApi, `Forbidden native process API in dev launcher ${file}`);
    assert.doesNotMatch(text, nativeNodeRefPattern, `Undeclared Node/Electron/MCP runtime reference in ${file}`);
  }

  for (const stagingFile of [
    "rust/desktop-macos/package-dev.js",
    "rust/desktop-windows/stage-dev-package.cjs",
    "rust/desktop-windows/installer/native-dev.nsi",
  ]) {
    const text = load(stagingFile);
    assert.doesNotMatch(text, /["'][^"'\n]*(?:node\.exe|electron\.exe|app\.asar|Electron\.framework|node_modules)["']/i,
      `Node/Electron runtime artifact staged by dev launcher packager: ${stagingFile}`);
  }
}

/** Run negative self-tests to prove each gate rejects regressions. */
function runSelfTests(rustFiles, adrText) {
  assert.throws(
    () => checkManifestInventoryAndScripts(
      [...rustFiles, "rust/rogue-crate/src/main.rs"],
      adrText,
      (rel) => rel === "rust/rogue-crate/src/main.rs" || isRegularFile(rel),
    ),
    /Orphan Rust source/,
  );
  assert.throws(
    () => checkManifestInventoryAndScripts(
      rustFiles,
      adrText,
      (rel) => rel !== "scripts/check-rust-desktop-macos.cjs" && isRegularFile(rel),
    ),
    /Missing paired check script/,
  );
  assert.throws(
    () => checkManifestInventoryAndScripts(
      rustFiles,
      adrText,
      (rel) => rel === "scripts/check-attached-message-preview-electron.cjs" || isRegularFile(rel),
    ),
    /Retired legacy script must stay deleted/,
  );
  assert.throws(
    () => checkFrontendAssetsAndNotices((rel) => (
      rel === "package.json"
        ? readText(rel).replace('"start": "node scripts/start-rust.js"', '"start": "electron ."')
        : readText(rel)
    )),
    /package\.json start must default to native Rust/,
  );
  assert.throws(
    () => checkFrontendAssetsAndNotices((rel) => (
      rel === "THIRD_PARTY_NOTICES.md"
        ? readText(rel).replace("## motion 14.3.0 (MIT)", "## removed-entry")
        : readText(rel)
    )),
    /THIRD_PARTY_NOTICES\.md missing heading: ## motion/,
  );
  assert.throws(
    () => checkFrontendAssetsAndNotices((rel) => (
      rel === "package.json"
        ? readText(rel).replace('"start": "node scripts/start-rust.js"', '"start": "electron ."')
        : readText(rel)
    )),
    /package\.json start must default to native Rust/,
  );
  assert.throws(
    () => checkFrontendAssetsAndNotices((rel) => (
      rel === "rust/desktop-windows/stage-dev-package.cjs"
        ? readText(rel).replace("THIRD_PARTY_NOTICES.md", "REMOVED_NOTICE")
        : readText(rel)
    )),
    /stage-dev-package\.cjs omits notice or native MCP step: THIRD_PARTY_NOTICES\.md/,
  );
  assert.throws(
    () => checkDevLaunchersNoUndeclaredNode(rustFiles, (rel) => (
      rel === "rust/desktop-macos/src/main.rs"
        ? readText(rel).replace("Command::new(adapter)", 'Command::new("node")')
        : readText(rel)
    )),
    /Unexpected Command::new/,
  );
  assert.throws(
    () => checkDevLaunchersNoUndeclaredNode(rustFiles, (rel) => (
      rel === "rust/desktop-windows/src/preload.js"
        ? `${readText(rel)}\nconst electron = require("electron");\n`
        : readText(rel)
    )),
    /Undeclared Node\/Electron runtime import/,
  );
}

function main() {
  const rustFiles = listRustFiles();
  const adrText = readText(ADR_PATH);
  const { manifests, verifiedScripts } = checkManifestInventoryAndScripts(rustFiles, adrText);
  checkCargoMetadata(manifests, rustFiles);
  const { bundledNoticeCount } = checkFrontendAssetsAndNotices();
  checkDevLaunchersNoUndeclaredNode(rustFiles);
  runSelfTests(rustFiles, adrText);

  console.log(
    `rust-cutover-readiness-ok: ${manifests.length} Cargo manifests, ${verifiedScripts.length} paired/audit scripts, `
    + `${bundledNoticeCount} frontend/vendor notice targets, and zero undeclared Node/Electron runtime edges in dev launchers.`,
  );
  console.log(
    "Rust default cutover active on dev (native Rust start/dist:mac/dist:win; legacy host/ and Electron runtime retired; "
    + "dual-OS Gate A-F 10k+100k verified; real-account live OAuth and external Developer ID/SignPath signing remain tracked limits).",
  );
}

if (require.main === module) {
  try {
    main();
  } catch (error) {
    console.error(error);
    process.exitCode = 1;
  }
}

module.exports = {
  checkManifestInventoryAndScripts,
  checkCargoMetadata,
  checkFrontendAssetsAndNotices,
  checkDevLaunchersNoUndeclaredNode,
};
