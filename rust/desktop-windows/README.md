# Windows x64 Rust desktop fixture

This developer host opens the unchanged renderer in a native WebView2 window using Wry and Tao. It reads the shared synthetic Templates snapshot through the existing Rust helper, which exits after each read. The window has a temporary WebView2 profile and serves local renderer assets. Only the fixture's explicit reads are available, and renderer subscriptions have no producer in this slice.

From a trusted checkout in a graphical Windows x64 session with Node.js, an x64 MSVC Rust toolchain and the WebView2 Runtime:

```powershell
node scripts/check-boot-path/feature-catalog.js
cargo build --locked --target x86_64-pc-windows-msvc --manifest-path rust/desktop-windows/Cargo.toml --bins
& rust/desktop-windows/target/x86_64-pc-windows-msvc/debug/morrow-desktop-windows.exe (Get-Location).Path --smoke
```

The smoke opens Templates, checks the rendered order, Unicode subject and formatted HTML, and checks the empty mailbox, mailbox errors and rejected oversized, unknown and write requests. Success requires closing the native window and receiving exactly four replies from the Rust helper. Omit `--smoke` to explore the fixture manually. Keep both executables beside each other. Regular app startup still uses Electron.
