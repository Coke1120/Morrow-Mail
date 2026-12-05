# Rust mail storage journal core

Part of [#874](https://github.com/Coke1120/Morrow-Mail/issues/874).
`rust/mail-storage` opens an existing SQLite checkpoint and rebuilds a private
working copy. The checkpoint and its `.journal.pending` and `.journal` files
remain usable by Electron's `host/mail/persistence.js`.

The profile holds a persistent `morrow-storage.lock` file. A Rust writer takes
a nonblocking exclusive OS lock for its lifetime. The OS releases the lock
after a process exit. The next writer discards the previous private working
copy while holding the lock. Use an application-owned local profile directory.
Electron does not acquire this lock. Stop and drain the legacy writer before
opening the Rust writer and release the Rust writer before returning to
Electron.

The journal starts each frame with the 80-byte `MORROWJ1` header. It holds
big-endian payload and JSON lengths and SHA-256 checksums for the header and
payload. The payload contains the generation, sequence and batched SQL
bindings as UTF-8 JSON followed by raw BLOBs in binding order. Numeric bindings
use JavaScript Number semantics. SQLite commits to the private working copy
before the writer appends and syncs the frame. The writer returns the sequence
only after the sync. A failed SQLite commit leaves the journal untouched. If
the append or sync fails, the writer truncates and syncs the journal back to its
previous length and requires reopening before further reads or writes. Reopening
rebuilds the working copy from the checkpoint and journal. An interruption after
a complete frame reaches disk and before acknowledgement can still leave a
recoverable transaction.

Replay checks the sealed journal first, followed by the active journal.
Records already represented by the checkpoint are skipped. A missing frame,
generation mismatch or invalid checksum stops recovery without truncating the
affected journal. Only the incomplete final frame of the active journal is
truncated and synced. Unix also syncs the profile directory when opening the
active journal. Windows uses the same file sync as Electron.

This slice leaves checkpoint creation, rotation, scheduling and runtime
selection with Electron. To roll back an adoption, stop Rust and let Electron
reopen the unchanged checkpoint and its compatible journals. A runtime
switch still needs exclusive ownership across both implementations and
platform smoke tests.

Validate with synthetic profiles and no mailbox credentials:

```sh
node scripts/check-rust-mail-storage.cjs
cargo test --locked --manifest-path rust/mail-storage/Cargo.toml
cargo clippy --locked --manifest-path rust/mail-storage/Cargo.toml --all-targets -- -D warnings
npm run check
```
