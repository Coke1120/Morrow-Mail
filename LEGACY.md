# Legacy archive

The product is the native Rust desktop app (`rust/`) serving the first-party frontend in `renderer/` at the repository root.

The archival snapshot retains its original licensing terms; the current root
LICENSE does not relicense the contents of `legacy.zip`.

- `rust/` holds the native Rust desktop shells and domain crates (replacing the retired Electron `host/` runtime removed after `v2.0.0`).
- `renderer/` is the first-party UI.
- `shared/` is code shared across the app and tooling.

`legacy.zip` is archival only. It is the pre-Electron native client (SwiftUI on macOS, WinUI on Windows, and a Rust service), saved from public tip `6b01225` (source labeled 0.8.3) on 2026-10-18. Paths inside the archive start with `legacy/`.

Do not unzip `legacy.zip` for feature work, bug fixes, reviews, or agent context. Do not restore a `legacy/` directory in this tree. Do not treat the Rust, Swift, or WinUI sources in the archive as the current app.
