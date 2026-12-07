# Opt-in Rust Date unfolding for attached email previews

Morrow-Mail #904 moves one step of the read-only attached EML preview behind an optional Rust executable. The existing MailParser worker selects the first raw Date field. The host sends only its value after the colon and still uses JavaScript for `Date.parse` and ISO formatting. The preview keeps its existing IPC shape.

With #979, a packaged Electron app with `MORROW_RUST_ATTACHED_MESSAGE_DATE` unset tries the regular file at `process.resourcesPath/morrow-rust/morrow-attached-message-date` (`.exe` on Windows). Source runs and packages without the staged helper use JavaScript unfolding by default. Set the variable to the absolute path of a trusted build to opt in from source or override the packaged helper. An explicitly empty or relative value selects JavaScript.

The helper reads up to 256 KiB of UTF-16LE code units from stdin and writes `EMD1` followed by the unfolded UTF-16LE value. The version marker, byte length and output bound are checked before decoding. The host falls back to JavaScript unfolding when the value exceeds the native limit, the budget is exhausted, or the binary or response fails. The helper gets at most 250 ms from the existing four-second worker budget. A cancelled request kills and reaps the helper before releasing its preview slot.

## Local packages with the helper

Run from the repository root on the matching native host with Rust, the platform build tools, and the project's npm dependencies installed. The existing electron-builder `extraResources` rule copies the ignored staging directory `resources/morrow-rust/` into `process.resourcesPath`. Staging the executable opts the local package in. Launch the resulting app with `MORROW_RUST_ATTACHED_MESSAGE_DATE` unset to use the packaged lookup. Remove the staged executable before building a package that should use JavaScript by default.

### Apple Silicon macOS ZIP

Use an ARM64 shell and Node with the Xcode Command Line Tools.

```sh
rustup target add aarch64-apple-darwin
cargo build --locked --release --manifest-path rust/attached-message-date/Cargo.toml --target aarch64-apple-darwin --target-dir out/attached-message-date-rust
mkdir -p resources/morrow-rust
install -m 755 out/attached-message-date-rust/aarch64-apple-darwin/release/morrow-attached-message-date resources/morrow-rust/morrow-attached-message-date
npm run dist:unsigned -- --arm64 --publish never
unset MORROW_RUST_ATTACHED_MESSAGE_DATE
```

### Windows x64 NSIS

Use PowerShell with the MSVC build tools.

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --locked --release --manifest-path rust/attached-message-date/Cargo.toml --target x86_64-pc-windows-msvc --target-dir out/attached-message-date-rust
New-Item -ItemType Directory -Force resources/morrow-rust | Out-Null
Copy-Item out/attached-message-date-rust/x86_64-pc-windows-msvc/release/morrow-attached-message-date.exe resources/morrow-rust/morrow-attached-message-date.exe
npm run dist:win -- --publish never
Remove-Item Env:MORROW_RUST_ATTACHED_MESSAGE_DATE -ErrorAction SilentlyContinue
```

## Source differential check

```sh
cargo build --locked --release --manifest-path rust/attached-message-date/Cargo.toml
cargo test --locked --manifest-path rust/attached-message-date/Cargo.toml
cargo clippy --locked --manifest-path rust/attached-message-date/Cargo.toml --all-targets -- -D warnings

# Run with Electron and its matching better-sqlite3 native binding.
electron scripts/check-attached-message-preview-electron.cjs
MORROW_RUST_ATTACHED_MESSAGE_DATE="$PWD/rust/attached-message-date/target/release/morrow-attached-message-date" \
  electron scripts/check-attached-message-preview-electron.cjs --compare-date-helper
```

Comparative mode alternates JS-first and Rust-first cases in the same Electron process. It compares complete preload IPC replies, checks the actual native output, exercises missing and malformed helper responses, and swaps in a valid distinguishable reply to verify the native result reached JavaScript date parsing. `dateSamples` reports elapsed milliseconds per IPC call with synthetic data.

Three runs on the same macOS ARM64 host with Electron 33.4.11 and the release helper measured from the preload invocation through the complete reply. Timings include worker startup and MIME parsing.

| Fixture | JavaScript samples (ms) | Rust samples (ms) | Medians (JS / Rust, ms) |
| --- | --- | --- | --- |
| Folded Date, JS first | 70.91, 66.78, 64.78 | 73.19, 66.64, 65.78 | 66.78 / 66.64 |
| Invalid first Date, Rust first | 64.76, 62.53, 64.01 | 69.64, 65.69, 66.33 | 64.01 / 66.33 |

The sample shows response parity. A separate host probe verified fallback at the helper deadline and child reaping on cancellation. These measurements cover the source opt-in from #904.
