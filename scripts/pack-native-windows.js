#!/usr/bin/env node
"use strict";

const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const {
  buildBlockmap,
  buildUpdateFeed,
  stageOptionalGoogleOauth,
  validatePublishOption,
} = require("./pack-native-macos");
const { generateFeatureCatalog } = require("./check-boot-path/feature-catalog");
const {
  parseCargoBuild,
  copyCrateLicenses,
  copyRustStandardLibraryNotices,
} = require("./rust-crate-licenses");
const { resolveTargetDir } = require("./lib/cargo-target-dir");

const ROOT = path.resolve(__dirname, "..");
const DEFAULT_OUT_DIR = path.join(ROOT, "dist");
const WIN_TARGET = "x86_64-pc-windows-msvc";
const PRODUCT_NAME = "Morrow Mail";
const INSTALLED_LAUNCHER = "Morrow Mail.exe";
const SETUP_NAME = "Morrow-Mail-Setup.exe";
const PORTABLE_NAME = "Morrow-Mail.exe";
const UNINSTALL_REG_KEY = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\MorrowMail";
const WEBVIEW2_CLIENT_GUID = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
const WEBVIEW2_DOWNLOAD_URL = "https://developer.microsoft.com/en-us/microsoft-edge/webview2/";
const ROOT_NOTICES = ["LICENSE", "LICENSE-APACHE-2.0", "LICENSE-MIT", "NOTICE", "THIRD_PARTY_NOTICES.md"];

const WINDOWS_CRATES = [
  ["desktop-windows", ["morrow-desktop-windows", "morrow-template-list"]],
  ["local-folder-list", ["morrow-local-folder-list"]],
  ["startup-upgrade-fixture", ["morrow-startup-upgrade-fixture"]],
  ["morrow-mcp-native", ["morrow-mcp-native"]],
];

function toWindowsVersionQuad(version) {
  const match = /^(\d+)\.(\d+)\.(\d+)(?:\.(\d+))?/.exec(String(version));
  if (!match) throw new Error(`Invalid Semver version for Windows metadata: ${version}`);
  return `${match[1]}.${match[2]}.${match[3]}.${match[4] ?? 0}`;
}

function webView2DetectionMacro() {
  return `!macro CheckWebView2Runtime
  StrCpy $R9 ""
  ReadEnvStr $R8 "MORROW_SIMULATE_MISSING_WEBVIEW2"
  \${If} $R8 != "1"
    SetRegView 32
    ReadRegStr $R9 HKLM "SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\${WEBVIEW2_CLIENT_GUID}" "pv"
    \${If} $R9 == ""
      SetRegView 64
      ReadRegStr $R9 HKLM "SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\${WEBVIEW2_CLIENT_GUID}" "pv"
    \${EndIf}
    \${If} $R9 == ""
      ReadRegStr $R9 HKCU "SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\${WEBVIEW2_CLIENT_GUID}" "pv"
    \${EndIf}
    SetRegView 64
  \${EndIf}
  \${If} $R9 == ""
    DetailPrint "Microsoft Edge WebView2 Evergreen Runtime (${WEBVIEW2_CLIENT_GUID}) not detected."
    MessageBox MB_OK|MB_ICONEXCLAMATION "Microsoft Edge WebView2 Runtime is required to run ${PRODUCT_NAME}.$\\r$\\n$\\r$\\nPlease install the Evergreen WebView2 Runtime from:\\r\\n${WEBVIEW2_DOWNLOAD_URL}$\\r$\\nand launch ${PRODUCT_NAME} again." /SD IDOK
    SetErrorLevel 2
    Abort
  \${EndIf}
  DetailPrint "Detected WebView2 Evergreen Runtime version: $R9"
!macroend`;
}

/**
 * Generate the production candidate NSIS installer script (production.nsi contract).
 */
function generateProductionNsis({ stageDir, outputFile, iconPath, version, copyright }) {
  const quad = toWindowsVersionQuad(version);
  return `Unicode true
!include "LogicLib.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"

!define PRODUCT "${PRODUCT_NAME}"
!define INSTALL_PATH "$LOCALAPPDATA\\${PRODUCT_NAME}"
!define UNINSTALL_KEY "${UNINSTALL_REG_KEY}"
!define LAUNCHER "${INSTALLED_LAUNCHER}"
!define UNINSTALLER "Uninstall.exe"
!define UPGRADE_WRITER "morrow-startup-upgrade-fixture.exe"
!define STAGE_DIR "${stageDir}"
!define OUTPUT_FILE "${outputFile}"
!define ICON_FILE "${iconPath}"

Name "\${PRODUCT}"
OutFile "\${OUTPUT_FILE}"
InstallDir "\${INSTALL_PATH}"
Icon "\${ICON_FILE}"
UninstallIcon "\${ICON_FILE}"
RequestExecutionLevel user
VIProductVersion "${quad}"
VIAddVersionKey "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey "FileDescription" "${PRODUCT_NAME} Installer"
VIAddVersionKey "CompanyName" "Leo Ho"
VIAddVersionKey "LegalCopyright" "${copyright}"
VIAddVersionKey "FileVersion" "${version}"
VIAddVersionKey "ProductVersion" "${version}"

Page directory
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

!macro Fail MESSAGE
  DetailPrint "\${MESSAGE}"
  MessageBox MB_OK|MB_ICONSTOP "\${MESSAGE}" /SD IDOK
  SetErrorLevel 1
  Abort
!macroend

!macro Init
  \${IfNot} \${IsNativeAMD64}
    !insertmacro Fail "${PRODUCT_NAME} requires native Windows x64."
  \${EndIf}
  SetShellVarContext current
  SetRegView 64
  \${If} $LOCALAPPDATA == ""
    !insertmacro Fail "Could not resolve the current user's Local AppData directory."
  \${EndIf}
!macroend

${webView2DetectionMacro()}

Function .onInit
  !insertmacro Init
  StrCpy $INSTDIR "\${INSTALL_PATH}"
  !insertmacro CheckWebView2Runtime
FunctionEnd

!macro WaitForUnlockedFile FILE_PATH
  \${If} \${FileExists} "\${FILE_PATH}"
    System::Call 'kernel32::GetFileAttributesW(w "\${FILE_PATH}") i.r2'
    IntOp $2 $2 & 0x410
    \${If} $2 != 0
      !insertmacro Fail "Refusing to overwrite reparse point or directory: \${FILE_PATH}"
    \${EndIf}
    StrCpy $R3 0
    \${Do}
      System::Call 'kernel32::CreateFileW(w "\${FILE_PATH}", i 0x40000000, i 0, p 0, i 3, i 0x00200080, p 0) p.r0'
      \${If} $0 != -1
      \${AndIf} $0 != 0
        System::Call 'kernel32::CloseHandle(p r0)'
        \${ExitDo}
      \${EndIf}
      IntOp $R3 $R3 + 1
      \${If} $R3 >= 60
        !insertmacro Fail "Close \${PRODUCT} and retry installation."
      \${EndIf}
      Sleep 250
    \${Loop}
  \${EndIf}
!macroend

Section "Install"
  System::Call 'kernel32::CreateDirectoryW(w "$INSTDIR", p 0) i.r0'
  \${If} $0 == 0
    ReadRegStr $1 HKCU "\${UNINSTALL_KEY}" "InstallLocation"
    \${If} $1 != "$INSTDIR"
      !insertmacro Fail "Install folder already exists or could not be created safely: $INSTDIR"
    \${EndIf}
    System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR") i.r2'
    IntOp $2 $2 & 0x410
    \${If} $2 != 16
      !insertmacro Fail "Refusing to upgrade over a reparse point or non-directory: $INSTDIR"
    \${EndIf}
  \${EndIf}

  \${GetParameters} $R0
  ClearErrors
  \${GetOptions} $R0 "/WAIT_PID=" $R2
  \${IfNot} \${Errors}
    IntOp $R2 $R2 + 0
    \${If} $R2 > 1
      System::Call 'kernel32::OpenProcess(i 0x00100000, i 0, i $R2) p.r0'
      \${If} $0 != 0
        System::Call 'kernel32::WaitForSingleObject(p r0, i 30000) i.r1'
        System::Call 'kernel32::CloseHandle(p r0)'
        \${If} $1 != 0
          !insertmacro Fail "Close \${PRODUCT} and retry installation."
        \${EndIf}
      \${EndIf}
    \${EndIf}
  \${EndIf}
  ClearErrors

  !insertmacro WaitForUnlockedFile "$INSTDIR\\\${LAUNCHER}"
  !insertmacro WaitForUnlockedFile "$INSTDIR\\\${UNINSTALLER}"
  !insertmacro WaitForUnlockedFile "$INSTDIR\\morrow-template-list.exe"
  !insertmacro WaitForUnlockedFile "$INSTDIR\\morrow-local-folder-list.exe"
  !insertmacro WaitForUnlockedFile "$INSTDIR\\morrow-mcp-native.exe"
  !insertmacro WaitForUnlockedFile "$INSTDIR\\\${UPGRADE_WRITER}"

  SetOutPath "$INSTDIR"
  ClearErrors
  File "\${STAGE_DIR}\\morrow-template-list.exe"
  File "\${STAGE_DIR}\\morrow-local-folder-list.exe"
  File "\${STAGE_DIR}\\morrow-mcp-native.exe"
  File "\${STAGE_DIR}\\\${UPGRADE_WRITER}"
  File "\${STAGE_DIR}\\icon.ico"
  File "\${STAGE_DIR}\\icon.png"
  File /r "\${STAGE_DIR}\\app"
  CreateDirectory "$INSTDIR\\app\\resources"
  File /r "\${STAGE_DIR}\\licenses"
  SetOutPath "$INSTDIR"
  File "\${STAGE_DIR}\\\${LAUNCHER}"
  \${If} \${Errors}
    !insertmacro Fail "Could not extract all \${PRODUCT} application files."
  \${EndIf}

  ClearErrors
  WriteUninstaller "$INSTDIR\\\${UNINSTALLER}"
  WriteRegStr HKCU "\${UNINSTALL_KEY}" "DisplayName" "\${PRODUCT}"
  WriteRegStr HKCU "\${UNINSTALL_KEY}" "DisplayVersion" "${version}"
  WriteRegStr HKCU "\${UNINSTALL_KEY}" "Publisher" "Leo Ho"
  WriteRegStr HKCU "\${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "\${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\\\${LAUNCHER}"
  WriteRegStr HKCU "\${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\\\${UNINSTALLER}"'
  \${If} \${Errors}
    !insertmacro Fail "Could not register \${PRODUCT} installation under $INSTDIR."
  \${EndIf}

  \${GetParameters} $R0
  ClearErrors
  \${GetOptions} $R0 "/LAUNCH" $R1
  \${IfNot} \${Errors}
    Exec '"$INSTDIR\\\${LAUNCHER}"'
  \${EndIf}
  ClearErrors
SectionEnd

Function un.onInit
  !insertmacro Init
  ReadRegStr $0 HKCU "\${UNINSTALL_KEY}" "InstallLocation"
  \${If} $0 == ""
  \${OrIf} $INSTDIR == ""
  \${OrIf} $0 == "$LOCALAPPDATA"
  \${OrIf} $INSTDIR != "$0"
  \${OrIf} $EXEPATH == "$0\\\${UNINSTALLER}"
    !insertmacro Fail "Run the registered uninstaller from its registered installation directory."
  \${EndIf}
FunctionEnd

# Refuse reparse points/junctions before recursive deletion can follow a redirected path.
Function un.CheckTree
  System::Call 'kernel32::GetFileAttributesW(w r0) i.r1'
  IntOp $1 $1 & 0x410
  \${If} $1 == 0
    Return
  \${EndIf}
  \${If} $1 != 16
    !insertmacro Fail "Refusing to delete reparse point or junction during uninstall: $0"
  \${EndIf}
  ClearErrors
  FindFirst $1 $2 "$0\\*"
  \${If} \${Errors}
    !insertmacro Fail "Could not read installation directory: $0"
  \${EndIf}
  \${Do}
    \${If} $2 != "."
    \${AndIf} $2 != ".."
      Push $0
      Push $1
      StrCpy $0 "$0\\$2"
      Call un.CheckTree
      Pop $1
      Pop $0
    \${EndIf}
    ClearErrors
    FindNext $1 $2
  \${LoopUntil} \${Errors}
  FindClose $1
FunctionEnd

Section "Uninstall"
  System::Call 'kernel32::SetCurrentDirectoryW(w "$LOCALAPPDATA") i.r0'
  \${If} $0 == 0
    !insertmacro Fail "Could not leave installation directory before removal."
  \${EndIf}
  StrCpy $0 "$INSTDIR"
  Call un.CheckTree

  ClearErrors
  Delete "$INSTDIR\\\${LAUNCHER}"
  \${If} \${Errors}
    !insertmacro Fail "Close \${PRODUCT} and retry uninstall."
  \${EndIf}
  Delete "$INSTDIR\\morrow-template-list.exe"
  Delete "$INSTDIR\\morrow-local-folder-list.exe"
  Delete "$INSTDIR\\morrow-mcp-native.exe"
  Delete "$INSTDIR\\\${UPGRADE_WRITER}"
  Delete "$INSTDIR\\icon.ico"
  Delete "$INSTDIR\\icon.png"
  \${If} \${Errors}
    !insertmacro Fail "Could not remove \${PRODUCT} application binaries from $INSTDIR."
  \${EndIf}
  ClearErrors
  IfFileExists "$INSTDIR\\app\\." 0 +2
    RMDir /r "$INSTDIR\\app"
  \${If} \${Errors}
    !insertmacro Fail "Could not remove \${PRODUCT} application assets from $INSTDIR\\app."
  \${EndIf}
  ClearErrors
  IfFileExists "$INSTDIR\\licenses\\." 0 +2
    RMDir /r "$INSTDIR\\licenses"
  \${If} \${Errors}
    !insertmacro Fail "Could not remove \${PRODUCT} license notices from $INSTDIR\\licenses."
  \${EndIf}
  ClearErrors
  Delete "$INSTDIR\\\${UNINSTALLER}"
  \${IfNot} \${Errors}
    RMDir "$INSTDIR"
  \${EndIf}
  \${If} \${Errors}
    \${IfNot} \${FileExists} "$INSTDIR\\\${UNINSTALLER}"
      System::Call 'kernel32::CopyFileW(w "$EXEPATH", w "$INSTDIR\\\${UNINSTALLER}", i 1) i.r0'
      \${If} $0 == 0
        !insertmacro Fail "Could not remove $INSTDIR or restore its uninstaller."
      \${EndIf}
    \${EndIf}
    !insertmacro Fail "Could not remove installation directory $INSTDIR because unexpected files remain."
  \${EndIf}
  ClearErrors
  DeleteRegKey HKCU "\${UNINSTALL_KEY}"
  \${If} \${Errors}
    !insertmacro Fail "Removed \${PRODUCT} files, but could not clear uninstall registry registration."
  \${EndIf}
SectionEnd
`;
}

/**
 * Generate the native single-file Portable Windows wrapper script (Morrow-Mail.exe).
 * Uses a per-run temporary folder and never writes Uninstall or protocol handler keys.
 */
function generatePortableNsis({ stageDir, outputFile, iconPath, version, copyright }) {
  const quad = toWindowsVersionQuad(version);
  return `Unicode true
!include "LogicLib.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"

!define PRODUCT "${PRODUCT_NAME}"
!define LAUNCHER "${INSTALLED_LAUNCHER}"
!define STAGE_DIR "${stageDir}"
!define OUTPUT_FILE "${outputFile}"
!define ICON_FILE "${iconPath}"

Name "\${PRODUCT} Portable"
OutFile "\${OUTPUT_FILE}"
Icon "\${ICON_FILE}"
SilentInstall silent
RequestExecutionLevel user
VIProductVersion "${quad}"
VIAddVersionKey "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey "FileDescription" "${PRODUCT_NAME} Portable"
VIAddVersionKey "CompanyName" "Leo Ho"
VIAddVersionKey "LegalCopyright" "${copyright}"
VIAddVersionKey "FileVersion" "${version}"
VIAddVersionKey "ProductVersion" "${version}"

${webView2DetectionMacro()}

Function .onInit
  \${IfNot} \${IsNativeAMD64}
    MessageBox MB_OK|MB_ICONSTOP "${PRODUCT_NAME} Portable requires native Windows x64." /SD IDOK
    SetErrorLevel 1
    Abort
  \${EndIf}
  SetRegView 64
  !insertmacro CheckWebView2Runtime
FunctionEnd

Section "PortableRun"
  InitPluginsDir
  SetOutPath "$PLUGINSDIR\\portable"
  File "\${STAGE_DIR}\\\${LAUNCHER}"
  File "\${STAGE_DIR}\\morrow-template-list.exe"
  File "\${STAGE_DIR}\\morrow-local-folder-list.exe"
  File "\${STAGE_DIR}\\morrow-mcp-native.exe"
  File "\${STAGE_DIR}\\morrow-startup-upgrade-fixture.exe"
  File "\${STAGE_DIR}\\icon.ico"
  File "\${STAGE_DIR}\\icon.png"
  File /r "\${STAGE_DIR}\\app"
  CreateDirectory "$PLUGINSDIR\\portable\\app\\resources"
  File /r "\${STAGE_DIR}\\licenses"
  System::Call 'kernel32::SetEnvironmentVariableW(w "PORTABLE_EXECUTABLE_FILE", w "$EXEPATH") i.r1'
  System::Call 'kernel32::SetEnvironmentVariableW(w "PORTABLE_EXECUTABLE_DIR", w "$EXEDIR") i.r2'
  \${If} $1 == 0
  \${OrIf} $2 == 0
    MessageBox MB_OK|MB_ICONSTOP "Could not initialize \${PRODUCT} Portable environment." /SD IDOK
    SetErrorLevel 1
    Abort
  \${EndIf}
  \${GetParameters} $R0
  ExecWait '"$PLUGINSDIR\\portable\\\${LAUNCHER}" $R0' $0
  SetErrorLevel $0
SectionEnd
`;
}

function findMakensis(explicitPath) {
  if (explicitPath) return explicitPath;
  if (process.env.MAKENSIS) return process.env.MAKENSIS;
  const standard = "C:\\Program Files (x86)\\NSIS\\makensis.exe";
  if (process.platform === "win32" && fs.existsSync(standard)) return standard;
  return "makensis";
}

function stageWindowsCandidate({ stageDir, binDir, cargoTargetDir }) {
  const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8"));
  const run = (program, ...args) => execFileSync(program, args, {
    cwd: ROOT,
    env: { ...process.env, CARGO_TARGET_DIR: cargoTargetDir },
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
    stdio: ["ignore", "pipe", "inherit"],
  });

  const appDir = path.join(stageDir, "app");
  const licensesDir = path.join(stageDir, "licenses");
  fs.mkdirSync(appDir, { recursive: true });
  fs.mkdirSync(licensesDir, { recursive: true });

  for (const [crate, binaries] of WINDOWS_CRATES) {
    const manifest = path.join("rust", crate, "Cargo.toml");
    const shared = ["--locked", "--manifest-path", manifest];
    let artifacts = [];
    if (binDir) {
      const metadata = JSON.parse(run("cargo", "metadata", ...shared, "--format-version", "1", "--filter-platform", WIN_TARGET));
      artifacts = metadata.packages.map((item) => ({ package_id: item.id, target: { name: item.name } }));
    } else {
      const output = run("cargo", "build", ...shared, "--release", "--target", WIN_TARGET, "--bins", "--message-format=json");
      const parsed = parseCargoBuild(output);
      artifacts = parsed.artifacts;
      for (const name of binaries) {
        const built = artifacts.find((item) => item.target.name === name && item.executable);
        if (!built?.executable) throw new Error(`Cargo did not produce ${name}.exe`);
        const destName = name === "morrow-desktop-windows" ? INSTALLED_LAUNCHER : `${name}.exe`;
        fs.copyFileSync(built.executable, path.join(stageDir, destName));
      }
    }
    if (binDir) {
      for (const name of binaries) {
        const src = path.join(binDir, `${name}.exe`);
        if (!fs.statSync(src, { throwIfNoEntry: false })?.isFile()) {
          throw new Error(`Missing prebuilt Windows binary: ${src}`);
        }
        const destName = name === "morrow-desktop-windows" ? INSTALLED_LAUNCHER : `${name}.exe`;
        fs.copyFileSync(src, path.join(stageDir, destName));
      }
    }
    copyCrateLicenses(run, shared, WIN_TARGET, artifacts, licensesDir);
  }

  for (const file of ROOT_NOTICES) {
    fs.copyFileSync(path.join(ROOT, file), path.join(licensesDir, file));
  }
  copyRustStandardLibraryNotices(ROOT, path.join(licensesDir, "rust-standard-library"));
  fs.writeFileSync(
    path.join(licensesDir, "README.txt"),
    "The repository notices also describe the Electron distribution. The Rust desktop uses native WebView2 and bundles the standalone native Rust morrow-mcp-native adapter with its Cargo crate licenses.\n",
  );

  for (const file of run("git", "ls-files", "-z", "--", "renderer", "shared", "resources").split("\0").filter(Boolean)) {
    if (path.basename(file) === ".gitkeep") continue;
    const dest = path.join(appDir, file);
    fs.mkdirSync(path.dirname(dest), { recursive: true });
    fs.copyFileSync(path.join(ROOT, file), dest);
  }
  fs.mkdirSync(path.join(appDir, "resources"), { recursive: true });
  stageOptionalGoogleOauth(ROOT, appDir);
  generateFeatureCatalog(
    path.join(appDir, "renderer/features"),
    path.join(appDir, "renderer/features-catalog.js"),
  );
  const theme = "rust/desktop-fixture/profile/settings.json";
  fs.mkdirSync(path.dirname(path.join(appDir, theme)), { recursive: true });
  fs.copyFileSync(path.join(ROOT, theme), path.join(appDir, theme));
  fs.copyFileSync(path.join(ROOT, "build/icon.ico"), path.join(stageDir, "icon.ico"));
  fs.copyFileSync(path.join(ROOT, "build/icon.png"), path.join(stageDir, "icon.png"));

  return pkg;
}

/**
 * Embed the application icon and VS_VERSIONINFO into a Cargo-built Windows
 * executable (creating RT_VERSION if absent) and verify the result.
 */
async function bakeWindowsCandidateExecutable(exePath, iconPath, metadata = {}) {
  const PE = await require("pe-library/cjs").load();
  const ResEdit = await require("resedit/cjs").load();
  const { verifyWindowsIcon } = require("./windows-icon");

  const version = metadata.version || "1.0.0";
  const productName = metadata.productName || PRODUCT_NAME;
  const companyName = metadata.companyName || "Leo Ho";
  const copyright = metadata.copyright || "Copyright (c) 2026 Leo Ho / HWL-HK";
  const quadParts = toWindowsVersionQuad(version).split(".").map(Number);

  const exe = PE.NtExecutable.from(fs.readFileSync(exePath));
  const res = PE.NtExecutableResource.from(exe);
  const iconFile = ResEdit.Data.IconFile.from(fs.readFileSync(iconPath));

  ResEdit.Resource.IconGroupEntry.replaceIconsForResource(
    res.entries,
    1,
    1033,
    iconFile.icons.map((item) => item.data),
  );

  const existingVi = ResEdit.Resource.VersionInfo.fromEntries(res.entries);
  const vi = existingVi[0] || ResEdit.Resource.VersionInfo.createEmpty();
  vi.lang = 1033;
  vi.fixedInfo.fileOS = ResEdit.Resource.VersionFileOS.NT_WINDOWS32;
  vi.fixedInfo.fileType = ResEdit.Resource.VersionFileType.Application;
  vi.setFileVersion(quadParts[0], quadParts[1], quadParts[2], quadParts[3], 1033);
  vi.setProductVersion(quadParts[0], quadParts[1], quadParts[2], quadParts[3], 1033);
  vi.setStringValues(
    { lang: 1033, codepage: 1200 },
    {
      CompanyName: companyName,
      FileDescription: productName,
      FileVersion: version,
      InternalName: productName,
      LegalCopyright: copyright,
      OriginalFilename: path.basename(exePath),
      ProductName: productName,
      ProductVersion: version,
    },
  );
  vi.outputToResourceEntries(res.entries);
  res.outputResource(exe);
  fs.writeFileSync(exePath, Buffer.from(exe.generate()));

  await verifyWindowsIcon(exePath, iconPath, { version, productName, companyName });
}

/**
 * Package native Windows x64 candidate artifacts (Morrow-Mail-Setup.exe,
 * Morrow-Mail-Setup.exe.blockmap, Morrow-Mail.exe Portable, and latest.yml).
 */
async function packNativeWindows(options = {}) {
  if (options.arch && options.arch !== "x64") {
    throw new Error(`pack-native-windows.js only supports --x64 (x86_64-pc-windows-msvc), got: ${options.arch}`);
  }
  if (options.publish !== undefined) {
    validatePublishOption(options.publish);
  }
  const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, "package.json"), "utf8"));
  const version = options.version || pkg.version;
  const outDir = path.resolve(options.outDir || DEFAULT_OUT_DIR);
  const copyright = pkg.build?.copyright || "Copyright (c) 2026 Leo Ho / HWL-HK";
  const iconPath = path.join(ROOT, "build/icon.ico");

  if (options.dryRun) {
    const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-win-dryrun-"));
    try {
      const stageDir = path.join(scratch, "stage");
      const setupExe = path.join(scratch, SETUP_NAME);
      const portableExe = path.join(scratch, PORTABLE_NAME);
      const productionNsi = generateProductionNsis({ stageDir, outputFile: setupExe, iconPath, version, copyright });
      assertProductionNsisLockContract(productionNsi);
      const portableNsi = generatePortableNsis({ stageDir, outputFile: portableExe, iconPath, version, copyright });
      return { dryRun: true, version, productionNsi, portableNsi };
    } finally {
      fs.rmSync(scratch, { recursive: true, force: true });
    }
  }

  if (process.platform !== "win32") {
    throw new Error("pack-native-windows.js full installer build requires Windows x64 (pass --dry-run on non-Windows hosts)");
  }

  const makensis = findMakensis(options.makensis);
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-native-windows-"));
  try {
    const stageDir = path.join(scratch, "stage");
    const cargoTargetDir = resolveTargetDir(ROOT, "rust/desktop-windows", options.cargoTargetDir);
    stageWindowsCandidate({ stageDir, binDir: options.binDir, cargoTargetDir });

    const launcherPath = path.join(stageDir, INSTALLED_LAUNCHER);
    try {
      await bakeWindowsCandidateExecutable(launcherPath, iconPath, {
        version,
        productName: PRODUCT_NAME,
        companyName: typeof pkg.author === "object" ? pkg.author.name : pkg.author || "Leo Ho",
        copyright,
      });
    } catch (error) {
      if (error?.code !== "MODULE_NOT_FOUND") throw error;
    }

    fs.mkdirSync(outDir, { recursive: true });
    const setupPath = path.join(outDir, SETUP_NAME);
    const portablePath = path.join(outDir, PORTABLE_NAME);
    const prodNsiPath = path.join(scratch, "production.nsi");
    const portNsiPath = path.join(scratch, "portable.nsi");
    const productionNsi = generateProductionNsis({ stageDir, outputFile: setupPath, iconPath, version, copyright });
    assertProductionNsisLockContract(productionNsi);
    fs.writeFileSync(prodNsiPath, productionNsi, "utf8");
    fs.writeFileSync(portNsiPath, generatePortableNsis({ stageDir, outputFile: portablePath, iconPath, version, copyright }), "utf8");

    execFileSync(makensis, [prodNsiPath], { cwd: ROOT, stdio: "inherit" });
    execFileSync(makensis, [portNsiPath], { cwd: ROOT, stdio: "inherit" });

    const blockmapPath = path.join(outDir, `${SETUP_NAME}.blockmap`);
    const feedPath = path.join(outDir, "latest.yml");
    fs.writeFileSync(blockmapPath, buildBlockmap(setupPath, SETUP_NAME));
    const feedInfo = buildUpdateFeed(setupPath, version, SETUP_NAME);
    fs.writeFileSync(feedPath, feedInfo.content, "utf8");

    return {
      outDir,
      setupPath,
      portablePath,
      blockmapPath,
      feedPath,
      version,
      size: feedInfo.size,
      sha512: feedInfo.sha512,
    };
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

function parseCliArgs(argv) {
  const opts = {};
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--dry-run") {
      opts.dryRun = true;
    } else if (arg === "--x64") {
      opts.arch = "x64";
    } else if (arg === "--arm64") {
      opts.arch = "arm64";
    } else if (arg === "--publish" && argv[i + 1]) {
      opts.publish = validatePublishOption(argv[++i]);
    } else if (arg.startsWith("--publish=")) {
      opts.publish = validatePublishOption(arg.slice("--publish=".length));
    } else if (arg === "--out-dir" && argv[i + 1]) {
      opts.outDir = argv[++i];
    } else if (arg.startsWith("--out-dir=")) {
      opts.outDir = arg.slice("--out-dir=".length);
    } else if (arg === "--makensis" && argv[i + 1]) {
      opts.makensis = argv[++i];
    } else if (arg.startsWith("--makensis=")) {
      opts.makensis = arg.slice("--makensis=".length);
    } else if (arg === "--bin-dir" && argv[i + 1]) {
      opts.binDir = argv[++i];
    } else if (arg.startsWith("--bin-dir=")) {
      opts.binDir = arg.slice("--bin-dir=".length);
    } else if (arg === "--version" && argv[i + 1]) {
      opts.version = argv[++i];
    } else if (arg.startsWith("--version=")) {
      opts.version = arg.slice("--version=".length);
    } else {
      throw new Error("Usage: node scripts/pack-native-windows.js [--x64] [--publish never] [--out-dir DIR] [--bin-dir DIR] [--makensis PATH] [--dry-run]");
    }
  }
  return opts;
}

if (require.main === module) {
  packNativeWindows(parseCliArgs(process.argv.slice(2)))
    .then((res) => {
      console.log(JSON.stringify({
        ok: true,
        dryRun: Boolean(res.dryRun),
        version: res.version,
        setupPath: res.setupPath || null,
        portablePath: res.portablePath || null,
        feedPath: res.feedPath || null,
      }, null, 2));
    })
    .catch((error) => {
      console.error(error?.message || String(error));
      process.exitCode = 1;
    });
}

function assertProductionNsisLockContract(script) {
  const assert = require("node:assert/strict");
  assert.ok(script.includes("!macro WaitForUnlockedFile FILE_PATH"), "production.nsi missing WaitForUnlockedFile macro");
  assert.ok(script.includes('${GetOptions} $R0 "/WAIT_PID=" $R2'), "production.nsi missing /WAIT_PID= parsing");
  assert.ok(script.includes("kernel32::OpenProcess(i 0x00100000, i 0, i $R2)"), "production.nsi missing OpenProcess wait");
  assert.ok(script.includes("kernel32::WaitForSingleObject(p r0, i 30000)"), "production.nsi missing WaitForSingleObject");
  assert.ok(
    script.includes("kernel32::CreateFileW(w \"${FILE_PATH}\", i 0x40000000, i 0, p 0, i 3, i 0x00200080, p 0)"),
    "production.nsi missing exclusive CreateFileW lock probe",
  );
  const installSection = script.slice(script.indexOf('Section "Install"'), script.indexOf("Function un.onInit"));
  const waitPidIdx = installSection.indexOf("/WAIT_PID=");
  const waitLauncherIdx = installSection.indexOf('!insertmacro WaitForUnlockedFile "$INSTDIR\\${LAUNCHER}"');
  const waitUninstIdx = installSection.indexOf('!insertmacro WaitForUnlockedFile "$INSTDIR\\${UNINSTALLER}"');
  const appExtractIdx = installSection.indexOf('File /r "${STAGE_DIR}\\app"');
  const launcherExtractIdx = installSection.indexOf('File "${STAGE_DIR}\\${LAUNCHER}"');
  const writeUninstIdx = installSection.indexOf('WriteUninstaller "$INSTDIR\\${UNINSTALLER}"');
  const writeVerIdx = installSection.indexOf('WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion"');
  assert.ok(waitPidIdx >= 0 && waitLauncherIdx > waitPidIdx && waitUninstIdx > waitPidIdx, "WaitForUnlockedFile must run after /WAIT_PID wait");
  assert.ok(waitLauncherIdx < appExtractIdx && waitUninstIdx < appExtractIdx, "Lock checks must run before extracting app/");
  assert.ok(launcherExtractIdx > appExtractIdx && writeUninstIdx > launcherExtractIdx && writeVerIdx > launcherExtractIdx,
    "Uninstall.exe and DisplayVersion must be written only after extracting Morrow Mail.exe");
}

module.exports = {
  INSTALLED_LAUNCHER,
  PORTABLE_NAME,
  PRODUCT_NAME,
  SETUP_NAME,
  UNINSTALL_REG_KEY,
  WEBVIEW2_CLIENT_GUID,
  WINDOWS_CRATES,
  WIN_TARGET,
  assertProductionNsisLockContract,
  bakeWindowsCandidateExecutable,
  generatePortableNsis,
  generateProductionNsis,
  packNativeWindows,
  parseCliArgs,
  stageWindowsCandidate,
};
