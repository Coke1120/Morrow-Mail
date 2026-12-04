# Rust ZIP directory previews in Electron

Experimental, tracked in #971. Set `MORROW_RUST_ZIP_DIRECTORY` to the absolute path of a trusted local build to try the shared Rust directory parser through the existing Electron attachment preview. By default the JavaScript worker handles previews. ZIP download checksums keep their separate opt-in.

The Electron host sends only the selected ZIP bytes on stdin and reads a bounded JSON reply containing entry names and sizes or a known preview error. The CLI uses the native Reader's parser and its 16 MiB input cap. Both parsers share the host's two preview slots and four-second request budget. The Rust attempt gets up to 200 ms within that budget. A missing, failed, timed-out or invalid reply falls back to the existing worker, including its CRC helper when configured. The host owns the helper, kills it on request cancellation and waits for it to close before releasing the slot.

```sh
cargo build --manifest-path rust/zip-directory/Cargo.toml --release --locked
MORROW_ZIP_DIRECTORY_TEST_HELPER="$PWD/rust/zip-directory/target/release/morrow-zip-directory" \
  node scripts/check-attachment-data-preview-electron.cjs
```
