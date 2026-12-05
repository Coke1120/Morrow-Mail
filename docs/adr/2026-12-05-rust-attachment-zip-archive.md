# Opt-in Rust attachment ZIP archive core

The attachment worker already has an optional Rust CRC-32 helper (#877). The Reader's Rust directory preview only returns metadata. This slice adds a separate Node entry, `host/zip-worker-rust.js`, for writing ZIP files and reading their verified entry bytes. The existing app, its JavaScript worker and both older helpers retain their current selection rules.

Set `MORROW_RUST_ZIP_ARCHIVE` to the absolute path of a trusted local helper, or pass that path as `executable` to the new entry. One helper process serves one job. It receives bounded binary frames on stdin, returns bytes on stdout and publishes completed entry counts on stderr. The adapter supports `AbortSignal`, kills and reaps the subprocess on cancellation, and applies a 30-second timeout. Export falls back to the existing worker if the helper is unavailable. Import requires the Rust validator so a rejected archive cannot reach the legacy ZIP reader. Import callers receive entries only after the whole job succeeds. The helper never opens a path from the archive or writes extracted files.

The core uses [zip-rs](https://docs.rs/crate/zip/8.6.0) with its Rust DEFLATE backend for archive layout, compression and CRC-32. Ordinary exports preserve order, names, DOS timestamps and uncompressed content. Header metadata and compressed bytes can differ. The Rust writer also strips trailing dots and spaces and prefixes Windows device names. The reader accepts single-disk classic ZIP files with flat, unique UTF-8 filenames and regular stored or deflated entries. It rejects unsafe names, encryption, special files, ZIP64, bad CRCs and inconsistent sizes. Limits are 65,535 entries, 64 MiB per entry, 128 MiB of expanded data, a 32 MiB directory and 192 MiB of input/output framing. The name frame cap is 4 KiB and exported names are clipped to 120 UTF-16 units. Legacy export retains its existing filename policy when the helper is unavailable.

```sh
cargo build --release --locked --manifest-path rust/zip-archive/Cargo.toml
node scripts/check-rust-zip-archive.cjs
```

The script uses the real worker and release helper with synthetic bytes to check archive content, names, CRCs, cancellation, errors and fallback. Native Windows and packaged-app execution are separate acceptance work.
