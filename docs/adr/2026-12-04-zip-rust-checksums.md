# Rust checksums for attachment ZIP downloads

Status: experimental. See #874 for whole-app migration and #875 for this slice.

The attachment ZIP worker can compute CRC-32 checksums using a dependency-free Rust helper. The worker still applies the existing ZIP names, compression, headers and file limits. The normal application uses its existing JavaScript calculation unless the developer sets `MORROW_RUST_ZIP_CRC32` to an absolute path to a trusted local build. An unavailable, timed-out or invalid-length response falls back to JavaScript before any ZIP bytes are emitted.

The helper is scoped to one archive. Little-endian file count and per-file lengths frame attachment bytes on stdin. Stdout carries exactly one little-endian checksum per file. The helper checks the existing file count and byte budgets and emits results only after complete input. The worker does not pass filenames, paths or provider data other than the bytes being checksummed. Cancellation rejects the request immediately. If Rust may still be active, the worker kills the helper and waits for its process and pipes to close. The queue releases ownership after the worker exits. A worker with no active helper can still be terminated immediately.

```sh
cargo build --manifest-path rust/zip-crc32/Cargo.toml --release --locked
MORROW_RUST_ZIP_CRC32="$PWD/rust/zip-crc32/target/release/morrow-zip-crc32" node scripts/check-zip-rust.js
cargo test --manifest-path rust/zip-crc32/Cargo.toml --locked
cargo clippy --manifest-path rust/zip-crc32/Cargo.toml --locked --all-targets -- -D warnings
```

On macOS, the smoke test observes CPU time in the real helper while checksumming two 32 MiB fixtures, cancels the job and requires the old PID to disappear before the next ZIP starts. It then extracts the next ZIP and checks its contents. On Windows, use the absolute path to the corresponding `.exe`. This experiment does not bundle a helper or select Rust by default. Native Windows execution, packaging and representative performance measurements are tracked in #874.
