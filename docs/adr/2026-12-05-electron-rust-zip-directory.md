# Rust ZIP directory previews in Electron

The shared Rust directory parser was introduced as an experiment in #971. With #975, a packaged Electron app with `MORROW_RUST_ZIP_DIRECTORY` unset tries the regular file at `process.resourcesPath/morrow-rust/morrow-zip-directory` (`.exe` on Windows) if present. Source runs and packages built without the helper use the JavaScript worker by default. Set `MORROW_RUST_ZIP_DIRECTORY` to the absolute path of a trusted local build to opt in from source or override the packaged helper. An explicitly empty or relative value selects JavaScript. ZIP download checksums keep their separate opt-in.

The Electron host sends only the selected ZIP bytes on stdin and reads a bounded JSON reply containing entry names and sizes or a known preview error. The CLI uses the native Reader's parser and its 16 MiB input cap. Both parsers share the host's two preview slots and four-second request budget. The Rust attempt gets up to 200 ms within that budget. A missing, failed, timed-out or invalid reply falls back to the existing worker, including its CRC helper when configured. The host owns the helper, kills it on request cancellation and waits for it to close before releasing the slot.

## Local packages with the helper

Run from the repository root on the matching native host with Rust, the platform build tools, and the project's npm dependencies installed. The existing electron-builder `extraResources` rule copies the ignored `resources/morrow-rust/` staging directory into `process.resourcesPath`. Unset `MORROW_RUST_ZIP_DIRECTORY` when trying the packaged helper. Remove the staged helper before building a package that should use JavaScript by default.

Windows x64 (PowerShell, MSVC build tools):

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --manifest-path rust/zip-directory/Cargo.toml --release --locked --target x86_64-pc-windows-msvc --target-dir out/zip-directory-rust
New-Item -ItemType Directory -Force resources/morrow-rust | Out-Null
Copy-Item out/zip-directory-rust/x86_64-pc-windows-msvc/release/morrow-zip-directory.exe resources/morrow-rust/morrow-zip-directory.exe
npm run dist:win -- --publish never
```

Apple silicon macOS (ARM64 shell and Node, Xcode Command Line Tools):

```sh
rustup target add aarch64-apple-darwin
cargo build --manifest-path rust/zip-directory/Cargo.toml --release --locked --target aarch64-apple-darwin --target-dir out/zip-directory-rust
mkdir -p resources/morrow-rust
install -m 755 out/zip-directory-rust/aarch64-apple-darwin/release/morrow-zip-directory resources/morrow-rust/morrow-zip-directory
npm run dist:unsigned -- --arm64 --publish never
```

## Source smoke check

```sh
cargo build --manifest-path rust/zip-directory/Cargo.toml --release --locked
MORROW_ZIP_DIRECTORY_TEST_HELPER="$PWD/rust/zip-directory/target/release/morrow-zip-directory" \
  node scripts/check-attachment-data-preview-electron.cjs
```
