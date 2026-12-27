# Morrow Mail Rust Development installer

This unsigned, unpublished NSIS package installs the Windows x64 Rust desktop fixture for the current user. It has its own name, directory and uninstall registration, separate from the released Electron app.

## Build on Windows x64

Run from the repository root in PowerShell with Node.js, Rust for `x86_64-pc-windows-msvc`, the Visual Studio C++ build tools and Windows SDK, and NSIS 3.11 or later. Put `makensis.exe` on PATH. The installed launcher needs the Microsoft Edge WebView2 Evergreen Runtime. Node.js is used for catalog generation and staging. The installed fixture runs without Node.js or Electron.

```powershell
$env:CARGO_TARGET_DIR = Join-Path (Get-Location).Path 'rust/desktop-windows/target'
$target = 'x86_64-pc-windows-msvc'

npm ci
if ($LASTEXITCODE -ne 0) { throw 'Dependency installation failed' }
node scripts/check-boot-path/feature-catalog.js
if ($LASTEXITCODE -ne 0) { throw 'Features catalog generation failed' }
cargo build --locked --target $target --manifest-path rust/desktop-windows/Cargo.toml --bins
if ($LASTEXITCODE -ne 0) { throw 'Launcher and Templates helper build failed' }
cargo build --locked --target $target --manifest-path rust/local-folder-list/Cargo.toml
if ($LASTEXITCODE -ne 0) { throw 'Local Folders helper build failed' }
cargo build --locked --target $target --manifest-path rust/morrow-mcp-native/Cargo.toml
if ($LASTEXITCODE -ne 0) { throw 'Native MCP stdio adapter build failed' }

$work = Join-Path ([IO.Path]::GetTempPath()) ('morrow-native-dev-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work -ErrorAction Stop | Out-Null
$stage = Join-Path $work 'stage'
$setup = Join-Path $work 'MorrowMailRustDevelopment-Setup.exe'
node rust/desktop-windows/stage-dev-package.cjs (Join-Path $env:CARGO_TARGET_DIR "$target/debug") $stage
if ($LASTEXITCODE -ne 0) { throw 'Development package staging failed' }
makensis "/DSTAGE_DIR=$stage" "/DOUTPUT_FILE=$setup" rust/desktop-windows/installer/native-dev.nsi
if ($LASTEXITCODE -ne 0) { throw 'NSIS build failed' }
$setup
```

The build embeds the staging tree with the same relative paths. The installed layout also includes the generated uninstaller.

```text
%LOCALAPPDATA%\Morrow Mail Rust Development\
  morrow-desktop-windows.exe
  morrow-template-list.exe
  morrow-local-folder-list.exe
  morrow-mcp-native.exe
  Uninstall.exe
  app\
    renderer\
    shared\
    resources\
    rust\desktop-fixture\profile\settings.json
  licenses\
    LICENSE
    LICENSE-APACHE-2.0
    LICENSE-MIT
    NOTICE
    THIRD_PARTY_NOTICES.md
    README.txt
    rust-standard-library\
    <crate>-<version>\
```

## Install, launch and uninstall

Run the setup executable as the current user. It uses the fixed folder shown above without elevation and ignores `/D`. Setup refuses an existing folder or uninstall key. Use `/S` for unattended checks.

The installer registers under the 64-bit HKCU key `Software\Microsoft\Windows\CurrentVersion\Uninstall\MorrowMailRustDevelopment`. `InstallLocation` is the fixed folder, `DisplayIcon` is the launcher path, and `UninstallString` is the quoted path to `Uninstall.exe`.

```powershell
$install = Start-Process -FilePath $setup -ArgumentList '/S' -Wait -PassThru
if ($install.ExitCode -ne 0) { throw "Installation failed ($($install.ExitCode))" }

$subkey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\MorrowMailRustDevelopment'
$hkcu = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry64')
try {
    $entry = $hkcu.OpenSubKey($subkey)
    if ($null -eq $entry) { throw 'Development uninstall entry is missing' }
    try {
        $launcher = $entry.GetValue('DisplayIcon')
        $installLocation = $entry.GetValue('InstallLocation')
        $uninstaller = Join-Path $installLocation 'Uninstall.exe'
    } finally {
        $entry.Dispose()
    }
} finally {
    $hkcu.Dispose()
}

Start-Process -FilePath $launcher -Wait
# After closing the fixture window:
$uninstall = Start-Process -FilePath $uninstaller -ArgumentList '/S' -Wait -PassThru
$hkcu = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry64')
try {
    $remaining = $hkcu.OpenSubKey($subkey)
    if ($null -ne $remaining) {
        $remaining.Dispose()
        throw 'The development uninstall key still exists'
    }
    if ($uninstall.ExitCode -ne 0 -or (Test-Path -LiteralPath $installLocation)) {
        throw 'The development installation was not fully removed'
    }
} finally {
    $hkcu.Dispose()
}
```

Apps & Features can also launch the registered uninstaller. If file removal fails, close the fixture and any applications holding its files, check the reported path for unexpected files or reparse points, and retry from the original location. If the folder is gone and only the registration remains, remove the dedicated key above before reinstalling. Keep personal files elsewhere. Setup and removal manage only the dedicated installation and registration. NSIS uses temporary working files, including a temporary copy of the uninstaller for self-removal.

## Check MCP from the installed package

Run the bundled native stdio adapter directly without Node.js (`%LOCALAPPDATA%\Morrow Mail Rust Development\morrow-mcp-native.exe`).
Data operations require an existing grant, private `--token-file`, `--installation <UUID>`, and a running compatible loopback bridge on `127.0.0.1:47831`.

Verify the staged zero-Node MCP package (`morrow-mcp-native.exe`, notices, no legacy `morrow-mcp.cjs`, and `initialize`/`ping`/`tools/list` in a Node-free environment):

```powershell
node scripts/check-rust-windows-package-mcp.cjs
```

Or run the full native MCP parity suite directly against the installed executable:

```powershell
node scripts/check-rust-morrow-mcp-native.cjs (Join-Path $env:LOCALAPPDATA 'Morrow Mail Rust Development/morrow-mcp-native.exe')
```

## Exercise a synthetic startup upgrade

Build with the same target directory and include the opt-in writer when staging
and compiling the installer. Use a new staging directory:

```powershell
cargo build --locked --target $target --manifest-path rust/startup-upgrade-fixture/Cargo.toml
if ($LASTEXITCODE -ne 0) { throw 'Startup upgrade writer build failed' }
$stage = Join-Path $work 'stage-upgrade'
node rust/desktop-windows/stage-dev-package.cjs (Join-Path $env:CARGO_TARGET_DIR "$target/debug") $stage --startup-upgrade-fixture
if ($LASTEXITCODE -ne 0) { throw 'Startup upgrade package staging failed' }
makensis "/DSTAGE_DIR=$stage" "/DOUTPUT_FILE=$setup" /DINCLUDE_STARTUP_UPGRADE rust/desktop-windows/installer/native-dev.nsi
if ($LASTEXITCODE -ne 0) { throw 'Startup upgrade NSIS build failed' }
```

After installing the package in a graphical Windows x64 session, run this from
the checkout using Node 24 and its installed JavaScript dependencies:

```powershell
node scripts/check-startup-upgrade-rust.js --windows-installed $launcher
```

The harness prepares a sealed 300-message synthetic copy under the current
user's local application-data Temp directory on NTFS and invokes the installed
launcher with `--startup-upgrade-fixture DIRECTORY --smoke`. The writer checks the
independent read-only backup, holds a single-writer lock and keeps file handles
open during SQLite recovery. Normal startup continues to use the disposable
WebView2 fixture. Use the harness with synthetic data only.

[Windows fixture path and journal design](../../../docs/adr/2026-12-04-windows-development-startup-upgrade.md)

## Fixture limits

The Rust host uses synthetic mail and Templates data, supports the read-only development fixture calls, and starts with a temporary WebView2 profile. `--smoke` exercises the bundled synthetic settings and renderer checks directly from the installed launcher. For optional Local Folders checks, use the disposable `--dev-profile` described in the fixture instructions. Real Morrow Mail profiles, credentials and provider operations are outside this fixture. [Windows fixture instructions](../README.md)
