# Windows x64 Rust desktop fixture

This developer host opens the unchanged renderer in a native WebView2 window using Wry and Tao. It reads the shared synthetic Templates snapshot through the existing Rust helper, which exits after each read. The window has a temporary WebView2 profile and serves local renderer assets. The fixture allows explicit reads and delivers the synthetic `mail:syncStatus` event to document-scoped listeners when the renderer reads `mail:getSyncStatus`.

From a trusted checkout in a graphical Windows x64 session with Node.js, an x64 MSVC Rust toolchain and the WebView2 Runtime:

```powershell
node scripts/check-boot-path/feature-catalog.js
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path rust/desktop-windows/Cargo.toml --bins
& rust/desktop-windows/target/x86_64-pc-windows-msvc/debug/morrow-desktop-windows.exe (Get-Location).Path --smoke
```

The smoke reads the saved theme from the checked-in synthetic `rust/desktop-fixture/profile/settings.json` and checks that the renderer applies it. It checks sync event delivery and unsubscribe, then opens Templates and checks the rendered order, Unicode subject and formatted HTML. It also checks the empty mailbox, mailbox errors and rejected oversized, unknown and write requests. Success requires closing the native window and receiving exactly four replies from the Rust helper. Omit `--smoke` to explore the fixture manually. Keep both executables beside each other. Regular app startup still uses Electron.

Use `--receipt-pdf-fixture` in place of `--smoke` to open the bundled Receipt PDF preview with a one-page synthetic sample. Save reports that file writes are disabled. Cancel or close the preview to return to the fixture shell. The regular smoke renders the PDF twice, exercises Save and Cancel, and checks that the retired preview cannot affect its replacement. The Electron host owns real message export and its save dialog.

To open a development window with a synthetic saved theme, use `--dev-profile` on its own:

The launcher checks the path against Rust's `std::env::temp_dir()`. Rust and .NET can spell the same Windows directory differently, so use the path returned by Rust directly when building the profile path.

```powershell
$probeDir = Join-Path ([IO.Path]::GetTempPath()) ('morrow-temp-probe-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $probeDir -ErrorAction Stop | Out-Null
try {
    $probeSource = Join-Path $probeDir 'temp_dir.rs'
    $probeExe = Join-Path $probeDir 'temp_dir.exe'
    $probeOutput = Join-Path $probeDir 'temp_dir.txt'
    @'
fn main() {
    let temp = std::env::temp_dir();
    let output = std::env::args_os().nth(1).expect("output path");
    std::fs::write(output, temp.to_str().expect("Unicode temporary path"))
        .expect("write temporary path");
}
'@ | Set-Content -LiteralPath $probeSource -Encoding Ascii -ErrorAction Stop
    rustc --target x86_64-pc-windows-msvc $probeSource -o $probeExe
    if ($LASTEXITCODE -ne 0) { throw 'Failed to build the Rust temporary-directory probe' }
    & $probeExe $probeOutput
    if ($LASTEXITCODE -ne 0) { throw 'Failed to read the Rust temporary directory' }
    $rustTemp = Get-Content -LiteralPath $probeOutput -Raw -Encoding UTF8 -ErrorAction Stop
} finally {
    Remove-Item -LiteralPath $probeDir -Recurse -Force
}
$profileDir = [IO.Path]::Combine($rustTemp, ('morrow-dev-profile-' + [guid]::NewGuid().ToString('N')))
New-Item -ItemType Directory -Path $profileDir -ErrorAction Stop | Out-Null
'{"theme":"dark"}' | Set-Content -LiteralPath (Join-Path $profileDir 'settings.json') -Encoding Ascii -ErrorAction Stop
& rust/desktop-windows/target/x86_64-pc-windows-msvc/debug/morrow-desktop-windows.exe (Get-Location).Path --dev-profile $profileDir
```

Use an absolute, direct child of the OS temporary directory named `morrow-dev-profile-*`. The launcher reads `theme` (`light` or `dark`) from a regular `settings.json` up to 4 KiB. Links, junctions, other reparse points and invalid settings stop startup. The fixture opens the file read-only.

For the Local Folders sidebar, build the x64 helper and place it beside the host:

```powershell
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path rust/local-folder-list/Cargo.toml
Copy-Item rust/local-folder-list/target/x86_64-pc-windows-msvc/debug/morrow-local-folder-list.exe rust/desktop-windows/target/x86_64-pc-windows-msvc/debug/
$env:TMPDIR = $rustTemp
python scripts/check-native-local-folders.py create
```

Launch with the returned profile as `--dev-profile`. Use only the disposable version-1 SQLite fixture (up to 8 MiB, with no journal sidecars). For renderer assertions, run `python scripts/check-native-local-folders.py stage-renderer SCRATCH_ROOT` and pass that new resource root as the first launch argument. After closing the window, run `python scripts/check-native-local-folders.py verify PROFILE SHA256` with the values from `create`.

## Stage and run a relocated development package

From the checkout, install the locked Node.js dependencies, generate the Features catalog and build the launcher and x64 helpers:

```powershell
npm ci
$env:CARGO_TARGET_DIR = Join-Path (Get-Location).Path 'rust/desktop-windows/target'
node scripts/check-boot-path/feature-catalog.js
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path rust/desktop-windows/Cargo.toml --bins
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path rust/local-folder-list/Cargo.toml
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path rust/morrow-mcp-native/Cargo.toml
$package = Join-Path $env:TEMP ('morrow-dev-package-' + [guid]::NewGuid().ToString('N'))
node rust/desktop-windows/stage-dev-package.cjs (Join-Path $env:CARGO_TARGET_DIR 'x86_64-pc-windows-msvc/debug') $package
& (Join-Path $package 'morrow-desktop-windows.exe')
```

The package keeps `morrow-template-list.exe`, `morrow-local-folder-list.exe`, and `morrow-mcp-native.exe` beside the launcher, with root, Cargo crate, and Rust standard library notices under `licenses/`. The `app` directory contains `renderer/`, `shared/`, `resources/` and the synthetic smoke settings under `rust/desktop-fixture/profile/`. Move the whole directory and launch the EXE from any working directory with no arguments. The target Windows x64 machine needs the WebView2 Runtime. The desktop launcher and bundled `morrow-mcp-native.exe` stdio adapter run without Node.js. Data operations still require an existing grant, private `--token-file`, `--installation <UUID>`, and a running compatible loopback bridge.

For native checks, pass `--smoke` or `--dev-profile $profileDir` directly to the staged EXE. An explicit resource root as the first argument overrides `app`; the helpers still resolve beside the EXE. The same disposable profile rules apply. This directory is for development fixtures.

For the read-only Reader ZIP preview, use the same
[synthetic ZIP check](../desktop-macos/README.md#read-only-reader-zip-preview)
with the Windows launcher path and Rust temporary directory as the two script
arguments. Verify the **ZIP Reader PASS** title and the SHA-256 receipt.


### Open a checkpointed synthetic mailbox

Pass `--isolated-mail-profile DIRECTORY` to the packaged launcher. Use an
absolute `morrow-dev-profile-*` child of the OS temporary directory containing
a stopped synthetic mailbox's `mail.sqlite`. The existing Mail list and Reader
show complete plain-text bodies from `INBOX` for synthetic accounts named
`<account-id>@example.invalid`. The source files are opened read-only.
A nonempty active or rotated journal produces a Mail status message asking for
replay. Unsafe paths, SQLite sidecars and an inconsistent checkpoint also
produce a Mail status message. Use a fresh checkpoint before trying again.
Launching without arguments continues to show the development demo.
