# Optional Rust EML header recognition

This slice of #874 moves the EML header recognition predicate behind an optional, dependency-free Rust executable. Set `MORROW_RUST_EML_HEADER` to the absolute path of a trusted local build to use it. An empty or invalid override selects JavaScript without checking bundled resources.

With the override unset, #986 lets packaged native Electron use a regular helper file at `process.resourcesPath/morrow-rust/morrow-eml-header` (with `.exe` on Windows). Packages without the helper and unpackaged runs use JavaScript. On Windows, `npm run dist:win` automatically builds and stages the x64 MSVC helper. Other packaging entry points can still stage it explicitly.

Electron still opens the selected file read-only, checks its identity and size, holds the original MIME bytes, and parses and commits those bytes through the existing import path. The helper receives only the existing 256 KiB maximum preview on stdin, which may include an initial portion of the body, plus an argument indicating whether the original fits in that preview. Its only result is a versioned accept or reject value. An unavailable helper, timeout or invalid reply uses the JavaScript predicate. Cancellation kills the child. Electron rechecks cancellation and file identity before using the result.

```sh
cargo build --manifest-path rust/eml-header/Cargo.toml --release --locked
cargo test --manifest-path rust/eml-header/Cargo.toml --locked
cargo clippy --manifest-path rust/eml-header/Cargo.toml --locked --all-targets -- -D warnings

# Run with Electron and its matching better-sqlite3 native binding.
env -u MORROW_RUST_EML_HEADER electron scripts/check-local-import-electron.cjs
MORROW_RUST_EML_HEADER="$PWD/rust/eml-header/target/release/morrow-eml-header" electron scripts/check-local-import-electron.cjs
MORROW_RUST_EML_HEADER="$PWD/rust/eml-header/missing" electron scripts/check-local-import-electron.cjs
```

The isolated macOS ARM64 Electron runs checked byte-for-byte storage and export, attachment bytes, duplicate handling, folded header-only messages, invalid and oversized files, truncated multipart messages, and cancellation. The same checks passed with an absent helper and one returning an invalid reply. A separate host check verified that cancellation reaped an active child and that a source modified while waiting was rejected.

Three alternating runs of the first four-file batch measured renderer start through the next terminal IPC status sample. JavaScript took 256.2, 237.0 and 232.5 ms. Rust took 247.1, 247.5 and 241.6 ms. The 25 ms polling interval and sample size limit the comparison. These results establish parity on the fixture and provide no evidence of a speedup. These measurements used unpackaged Electron.
