# First Rust migration slice for MBOX line scanning

Start on the `rust` branch with the byte-level scanner shared by MBOX import
and export verification. Rust finds LF boundaries in each bounded read.
The Electron host still owns the open file, absolute offsets, progress,
cancellation, limits, envelope and header validation, and MIME/archive writes.
The existing renderer and preload/IPC contracts require no migration for this slice.

For developer testing, build the scanner from this checkout and pass its
absolute path to the host. It runs without a shell or inherited environment
and receives only the bytes of the bounded read through a pipe. Each reader
starts at most one scanner process, with one request outstanding. Use only the
scanner built from this checkout because the host trusts its reported LF offsets.
A missing, failed, unresponsive, or detectably invalid helper falls back to
JavaScript for the same chunk before yielding its lines. The reader closes
the helper on exhaustion, cancellation, error, and early exit.

```sh
cargo build --release --offline --locked --manifest-path rust/mbox-scan/Cargo.toml
node scripts/check-mbox-rust.js
MORROW_MBOX_SCAN="$PWD/rust/mbox-scan/target/release/morrow-mbox-scan" \
  node --test scripts/check-mbox-import.js scripts/check-mbox-import-host.js
```

The default is JavaScript. This slice leaves release packaging to a later
change. The initial macOS ARM64 comparison used 16,384 synthetic messages
(33,264,794 source bytes), three separate runs per reader on the same file.
The baseline at `2fc5bed` took a median 146 ms and the opt-in Rust reader
took 174 ms, including the process and pipe overhead. Both produced the same
entry count and SHA-256 of the concatenated raw entries. These timings are
local measurements and do not establish a speedup. Keep Rust opt-in while
evaluating larger migration slices and packaging.
