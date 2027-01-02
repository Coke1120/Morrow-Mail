#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const yaml = require("js-yaml");
const { generatePackageManifests, parseCliArgs } = require("./generate-package-manifests");
const {
  PRODUCT_NAME,
  SETUP_NAME,
  UNINSTALL_REG_KEY,
} = require("./pack-native-windows");

const ROOT = path.resolve(__dirname, "..");
const TEMPLATE_VERSION = "2.4.7";
const REPO_URL = "https://github.com/Coke1120/Morrow-Mail";
const LICENSE_ID = "LicenseRef-Apache-2.0-NC";
const LICENSE_URL = `${REPO_URL}/blob/main/LICENSE`;
const PLACEHOLDER_SHA = "0".repeat(64);
const SYNTHETIC_MAC_SHA = "a".repeat(64);
const SYNTHETIC_WIN_SHA = "b".repeat(64);

function hasRuby() {
  try {
    execFileSync("ruby", ["-v"], { stdio: "ignore" });
    return true;
  } catch {
    return false;
  }
}

function checkRubySyntax(filePath) {
  execFileSync("ruby", ["-c", filePath], { stdio: "pipe", encoding: "utf8" });
}

function assertNoOpenSourceClaims(filePath, content) {
  assert.ok(
    !/open[- ]source/i.test(content),
    `${filePath} must describe Morrow Mail as source-available (Apache 2.0-NC), never open-source`,
  );
}

function validateHomebrewCaskContent(content, expectedVersion, expectedSha, { allowPlaceholder = false } = {}) {
  assertNoOpenSourceClaims("morrow-mail.rb", content);
  assert.ok(content.includes('cask "morrow-mail" do'), "Missing cask stanza");
  assert.ok(content.includes(`version "${expectedVersion}"`), "Cask version mismatch");
  assert.ok(content.includes(`sha256 "${expectedSha.toLowerCase()}"`), "Cask sha256 mismatch");
  if (allowPlaceholder && expectedSha === PLACEHOLDER_SHA) {
    assert.match(content, /PLACEHOLDER/i, "Placeholder cask must clearly label placeholder SHA-256");
  }
  assert.ok(
    content.includes(`url "${REPO_URL}/releases/download/v#{version}/Morrow-Mail-arm64-mac.zip"`),
    "Cask download URL must target Morrow-Mail-arm64-mac.zip",
  );
  assert.ok(content.includes('depends_on arch: :arm64'), "Cask must require arm64");
  assert.ok(content.includes('depends_on macos: ">= :ventura"'), "Cask must require macOS Ventura (13.0+)");
  assert.ok(content.includes(`app "${PRODUCT_NAME}.app"`), "Cask app bundle mismatch");
  assert.ok(
    content.includes('binary "#{appdir}/Morrow Mail.app/Contents/MacOS/morrow-mcp-native"'),
    "Cask must expose morrow-mcp-native binary",
  );
  assert.ok(content.includes("~/Library/Application Support/Morrow Mail"), "Cask zap missing primary profile dir");
  assert.ok(content.includes("~/Library/Application Support/morrow-mail"), "Cask zap missing legacy profile dir");
  assert.ok(content.includes("xattr -dr com.apple.quarantine"), "Cask caveats must document ad-hoc Gatekeeper command");
  assert.ok(content.includes(LICENSE_ID), "Cask caveats must reference LicenseRef-Apache-2.0-NC");
  assert.ok(content.includes(LICENSE_URL), "Cask caveats must reference LICENSE URL");
}

function validateWingetBundle(dir, expectedVersion, expectedSha, { allowPlaceholder = false } = {}) {
  const versionPath = path.join(dir, "Coke1120.MorrowMail.yaml");
  const installerPath = path.join(dir, "Coke1120.MorrowMail.installer.yaml");
  const localePath = path.join(dir, "Coke1120.MorrowMail.locale.en-US.yaml");

  const rawVersion = fs.readFileSync(versionPath, "utf8");
  const rawInstaller = fs.readFileSync(installerPath, "utf8");
  const rawLocale = fs.readFileSync(localePath, "utf8");

  assertNoOpenSourceClaims(versionPath, rawVersion);
  assertNoOpenSourceClaims(installerPath, rawInstaller);
  assertNoOpenSourceClaims(localePath, rawLocale);

  if (allowPlaceholder && expectedSha === PLACEHOLDER_SHA) {
    assert.match(rawInstaller, /PLACEHOLDER/i, "Placeholder Winget installer must clearly label placeholder SHA-256");
  }

  const ver = yaml.load(rawVersion, { schema: yaml.JSON_SCHEMA });
  const inst = yaml.load(rawInstaller, { schema: yaml.JSON_SCHEMA });
  const loc = yaml.load(rawLocale, { schema: yaml.JSON_SCHEMA });

  assert.equal(ver.PackageIdentifier, "Coke1120.MorrowMail");
  assert.equal(ver.PackageVersion, expectedVersion);
  assert.equal(ver.DefaultLocale, "en-US");
  assert.equal(ver.ManifestType, "version");
  assert.equal(ver.ManifestVersion, "1.6.0");

  const expectedProductCode = UNINSTALL_REG_KEY.split("\\").pop();
  assert.equal(inst.PackageIdentifier, "Coke1120.MorrowMail");
  assert.equal(inst.PackageVersion, expectedVersion);
  assert.deepEqual(inst.Platform, ["Windows.Desktop"]);
  assert.equal(inst.InstallerType, "nullsoft");
  assert.equal(inst.Scope, "user");
  assert.equal(inst.InstallerSwitches.Silent, "/S");
  assert.equal(inst.InstallerSwitches.SilentWithProgress, "/S");
  assert.equal(inst.ManifestType, "installer");
  assert.equal(inst.ManifestVersion, "1.6.0");
  assert.equal(inst.Dependencies.PackageDependencies[0].PackageIdentifier, "Microsoft.EdgeWebView2Runtime");
  assert.equal(inst.AppsAndFeaturesEntries.length, 1);
  assert.deepEqual(inst.AppsAndFeaturesEntries[0], {
    DisplayName: PRODUCT_NAME,
    Publisher: "Leo Ho",
    DisplayVersion: expectedVersion,
    ProductCode: expectedProductCode,
    InstallerType: "nullsoft",
  });
  assert.equal(inst.Installers.length, 1);
  assert.deepEqual(inst.Installers[0], {
    Architecture: "x64",
    InstallerUrl: `${REPO_URL}/releases/download/v${expectedVersion}/${SETUP_NAME}`,
    InstallerSha256: expectedSha.toUpperCase(),
    ProductCode: expectedProductCode,
  });

  assert.equal(loc.PackageIdentifier, "Coke1120.MorrowMail");
  assert.equal(loc.PackageVersion, expectedVersion);
  assert.equal(loc.PackageLocale, "en-US");
  assert.equal(loc.Publisher, "Leo Ho");
  assert.equal(loc.PackageName, PRODUCT_NAME);
  assert.equal(loc.License, LICENSE_ID);
  assert.equal(loc.LicenseUrl, LICENSE_URL);
  assert.equal(loc.ManifestType, "defaultLocale");
  assert.equal(loc.ManifestVersion, "1.6.0");
  assert.equal(loc.ReleaseNotesUrl, `${REPO_URL}/releases/tag/v${expectedVersion}`);
}

function run() {
  const rubyAvailable = hasRuby();

  // 1. Validate generator line-count budget and committed templates/docs.
  const genLines = fs.readFileSync(path.join(ROOT, "scripts/generate-package-manifests.js"), "utf8").split(/\r?\n/).length;
  assert.ok(genLines <= 180, `scripts/generate-package-manifests.js must be <= 180 lines (got ${genLines})`);

  const committedCaskPath = path.join(ROOT, "packaging/homebrew/Casks/morrow-mail.rb");
  const committedCask = fs.readFileSync(committedCaskPath, "utf8");
  validateHomebrewCaskContent(committedCask, TEMPLATE_VERSION, PLACEHOLDER_SHA, { allowPlaceholder: true });
  if (rubyAvailable) checkRubySyntax(committedCaskPath);

  const committedWingetDir = path.join(
    ROOT,
    "packaging/winget/manifests/c/Coke1120/MorrowMail",
    TEMPLATE_VERSION,
  );
  validateWingetBundle(committedWingetDir, TEMPLATE_VERSION, PLACEHOLDER_SHA, { allowPlaceholder: true });

  for (const docRel of ["packaging/homebrew/README.md", "packaging/winget/README.md"]) {
    const docText = fs.readFileSync(path.join(ROOT, docRel), "utf8");
    assertNoOpenSourceClaims(docRel, docText);
    assert.ok(docText.includes(LICENSE_ID), `${docRel} must reference ${LICENSE_ID}`);
    assert.ok(docText.includes("scripts/generate-package-manifests.js"), `${docRel} must document generator`);
  }

  // 2. Deterministic generation from synthetic provenance JSON fixtures and direct flags.
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-pkg-manifests-"));
  try {
    const macProvPath = path.join(scratch, "release-provenance-macos.json");
    const winProvPath = path.join(scratch, "release-provenance-windows.json");
    fs.writeFileSync(
      macProvPath,
      JSON.stringify({
        schemaVersion: 1,
        platform: "macos",
        version: "2.5.0",
        commit: "1".repeat(40),
        runId: "12345",
        runAttempt: "1",
        files: [{ name: "Morrow-Mail-arm64-mac.zip", size: 16397138, sha256: SYNTHETIC_MAC_SHA }],
      }, null, 2),
      "utf8",
    );
    fs.writeFileSync(
      winProvPath,
      JSON.stringify({
        schemaVersion: 1,
        platform: "windows",
        version: "2.5.0",
        commit: "1".repeat(40),
        runId: "12346",
        runAttempt: "1",
        files: [
          { name: "Morrow-Mail-Setup.exe", size: 15466496, sha256: SYNTHETIC_WIN_SHA },
          { name: "Morrow-Mail.exe", size: 15424512, sha256: "c".repeat(64) },
        ],
      }, null, 2),
      "utf8",
    );

    const outProv = path.join(scratch, "out-prov");
    const outFlags = path.join(scratch, "out-flags");
    fs.mkdirSync(outProv);
    fs.mkdirSync(outFlags);

    const resProv = generatePackageManifests({
      version: "2.5.0",
      macosProvenance: macProvPath,
      windowsProvenance: winProvPath,
      outDir: outProv,
    });
    const resFlags = generatePackageManifests(parseCliArgs([
      "--version=2.5.0",
      "--mac-sha256",
      SYNTHETIC_MAC_SHA.toUpperCase(),
      "--win-setup-sha256",
      SYNTHETIC_WIN_SHA.toLowerCase(),
      "--out-dir",
      outFlags,
    ]));

    assert.deepEqual(resProv.files, resFlags.files, "Provenance and explicit flag outputs must be byte-identical");
    const genCaskPath = path.join(outProv, "packaging/homebrew/Casks/morrow-mail.rb");
    validateHomebrewCaskContent(fs.readFileSync(genCaskPath, "utf8"), "2.5.0", SYNTHETIC_MAC_SHA);
    if (rubyAvailable) checkRubySyntax(genCaskPath);
    validateWingetBundle(
      path.join(outProv, "packaging/winget/manifests/c/Coke1120/MorrowMail/2.5.0"),
      "2.5.0",
      SYNTHETIC_WIN_SHA,
    );

    // 2b. Verify real CLI invocation matches library output byte-for-byte.
    const outCli = path.join(scratch, "out-cli");
    fs.mkdirSync(outCli);
    const cliStdout = execFileSync(
      process.execPath,
      [
        path.join(ROOT, "scripts/generate-package-manifests.js"),
        "--macos-provenance",
        macProvPath,
        "--windows-provenance",
        winProvPath,
        "--out-dir",
        outCli,
      ],
      { encoding: "utf8" },
    );
    const cliResult = JSON.parse(cliStdout);
    assert.equal(cliResult.ok, true);
    assert.equal(cliResult.version, "2.5.0");
    assert.equal(cliResult.files.length, 4);
    for (const rel of Object.keys(resProv.files)) {
      assert.equal(
        fs.readFileSync(path.join(outCli, rel), "utf8"),
        resProv.files[rel],
        `CLI output mismatch for ${rel}`,
      );
    }

    // 2c. Verify scientific-notation-like hex digest stays a 64-char string in YAML 1.2.
    const sciSha = `${"1234567890".repeat(6)}e123`;
    const outSci = path.join(scratch, "out-sci");
    fs.mkdirSync(outSci);
    generatePackageManifests({
      version: "2.5.1",
      macSha256: sciSha,
      winSetupSha256: sciSha,
      outDir: outSci,
    });
    validateWingetBundle(
      path.join(outSci, "packaging/winget/manifests/c/Coke1120/MorrowMail/2.5.1"),
      "2.5.1",
      sciSha,
    );

    // 3. Negative security & validation checks.
    assert.throws(
      () => generatePackageManifests({ version: "2.5.0-beta.1", macSha256: SYNTHETIC_MAC_SHA, winSetupSha256: SYNTHETIC_WIN_SHA, write: false }),
      /Invalid stable SemVer/,
      "Must reject prerelease / invalid SemVer",
    );
    assert.throws(
      () => generatePackageManifests({ version: "../2.5.0", macSha256: SYNTHETIC_MAC_SHA, winSetupSha256: SYNTHETIC_WIN_SHA, write: false }),
      /Invalid stable SemVer/,
      "Must reject path traversal in version",
    );
    assert.throws(
      () => generatePackageManifests({ version: "2.5.0", macSha256: PLACEHOLDER_SHA, winSetupSha256: SYNTHETIC_WIN_SHA, write: false }),
      /Invalid macOS SHA-256/,
      "Must reject all-zero placeholder macOS SHA-256",
    );
    assert.throws(
      () => generatePackageManifests({ version: "2.5.0", macSha256: SYNTHETIC_MAC_SHA, winSetupSha256: "deadbeef", write: false }),
      /Invalid Windows SHA-256/,
      "Must reject short Windows SHA-256",
    );

    const symlinkProv = path.join(scratch, "symlink-prov.json");
    fs.symlinkSync(macProvPath, symlinkProv);
    assert.throws(
      () => generatePackageManifests({ version: "2.5.0", macosProvenance: symlinkProv, windowsProvenance: winProvPath, write: false }),
      (err) => err && (err.code === "ELOOP" || /symlink|regular file/i.test(err.message)),
      "Must reject symlink provenance file via O_NOFOLLOW",
    );

    const oversizedProv = path.join(scratch, "oversized-prov.json");
    fs.writeFileSync(oversizedProv, `{"pad":"${"x".repeat(70000)}"}`, "utf8");
    assert.throws(
      () => generatePackageManifests({ version: "2.5.0", macosProvenance: oversizedProv, windowsProvenance: winProvPath, write: false }),
      /out of bounds/,
      "Must reject oversized provenance JSON",
    );

    assert.throws(
      () => generatePackageManifests({ version: "2.6.0", macosProvenance: macProvPath, windowsProvenance: winProvPath, write: false }),
      /Version mismatch/,
      "Must reject mismatched version vs provenance",
    );

    const symlinkOut = path.join(scratch, "symlink-out");
    fs.symlinkSync(outProv, symlinkOut);
    assert.throws(
      () => generatePackageManifests({ version: "2.5.0", macSha256: SYNTHETIC_MAC_SHA, winSetupSha256: SYNTHETIC_WIN_SHA, outDir: symlinkOut }),
      /symlinked output root/,
      "Must reject symlinked outDir",
    );
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }

  console.log(`package-manifests-ok: templates, generator (${genLines} lines), ruby=${rubyAvailable ? "checked" : "skipped"}, YAML 1.6.0, and negative security checks passed`);
}

if (require.main === module) {
  try {
    run();
  } catch (error) {
    console.error(error?.stack || error?.message || String(error));
    process.exitCode = 1;
  }
}

module.exports = { run };
