# Windows x64 Rust desktop fixture

This developer host opens the unchanged renderer in a native WebView2 window using Wry and Tao. It reads the shared synthetic Templates snapshot through the existing Rust helper, which exits after each read. The window has a temporary WebView2 profile and serves local renderer assets. The fixture allows explicit reads and delivers the synthetic `mail:syncStatus` event to document-scoped listeners when the renderer reads `mail:getSyncStatus`.

From a trusted checkout in a graphical Windows x64 session with Node.js, an x64 MSVC Rust toolchain and the WebView2 Runtime:

```powershell
node scripts/check-boot-path/feature-catalog.js
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path rust/desktop-windows/Cargo.toml --bins
& rust/desktop-windows/target/x86_64-pc-windows-msvc/debug/morrow-desktop-windows.exe (Get-Location).Path --smoke
```

The smoke reads the saved theme from the checked-in synthetic `rust/desktop-fixture/profile/settings.json` and checks that the renderer applies it. It checks sync event delivery and unsubscribe, then opens Templates and checks the rendered order, Unicode subject and formatted HTML. It also checks the empty mailbox, mailbox errors and rejected oversized, unknown and write requests. Success requires closing the native window and receiving exactly four replies from the Rust helper. Omit `--smoke` to explore the fixture manually. Keep both executables beside each other. Regular app startup still uses Electron.

To open a development window with a synthetic saved theme, use `--dev-profile` on its own:

```powershell
$profileDir = Join-Path ([IO.Path]::GetTempPath()) ('morrow-dev-profile-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $profileDir | Out-Null
'{"theme":"dark"}' | Set-Content -LiteralPath (Join-Path $profileDir 'settings.json') -Encoding Ascii
& rust/desktop-windows/target/x86_64-pc-windows-msvc/debug/morrow-desktop-windows.exe (Get-Location).Path --dev-profile $profileDir
```

Use an absolute, direct child of the OS temporary directory named `morrow-dev-profile-*`. The launcher reads `theme` (`light` or `dark`) from a regular `settings.json` up to 4 KiB. Links, junctions, other reparse points and invalid settings stop startup. The fixture opens the file read-only.
