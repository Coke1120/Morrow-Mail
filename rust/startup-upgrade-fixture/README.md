# Startup SQLite upgrade fixture (#914, #917)

Run this developer smoke test from the repository root on macOS or Linux with
Node 24, Git, and Cargo.
Install the JavaScript dependencies for the Node runtime used by the smoke test.

```sh
npm ci --ignore-scripts --no-audit --no-fund
npm rebuild better-sqlite3
node scripts/check-startup-upgrade-rust.js
```

The smoke script builds the locked Rust crate with bundled SQLite. It stages the
legacy reader and persistence code from `e0fb332a750af5a41fd1edc2373dd1e79fc1fb1b`
and seeds its real schema with the 300-message pattern from
`scripts/check-startup-upgrade.js`. The enlarged body, `NULL`, empty strings,
JavaScript whitespace, and zero-width spaces are checked in both copies.

The checkout Rust binary accepts zero arguments and opens a fixed `fixture.sqlite` in the
script's private directory under this crate's `target/`. It checks the canonical
directory and a marker bound to the fixture's device and inode. The database,
marker, and any rollback journal must be single-link regular files owned by the
directory owner. The binary refuses WAL and SHM sidecars. It also rejects journals
at least 16 bytes long that end with the SQLite super-journal magic. Bundled SQLite
handles local rollback journal recovery on open. The script removes its test
directory when it finishes.

The smoke test checks the column, pending index, and insert/update triggers
against the current JavaScript migration. Rust updates pending IDs in order,
commits at most 64 IDs per batch, and checks the 8 ms budget after each message.
The budget can be exceeded by one SQLite update or a commit. The child waits
after each commit. The harness checks the committed prefix and installs a trigger
that rejects rewrites of completed rows before sending `SIGKILL`. Restart
processes only the remaining rows.

With the harness-only `MORROW_STARTUP_FIXTURE_PRECOMMIT=1` opt-in, the child
flushes dirty pages to the database and waits before committing the batch. The
harness sends `SIGKILL`, verifies the hot journal header and its synced page
count, and restarts the same sealed copy. SQLite clears the journal, all 300
rows are pending on restart, and the harness checks the final metadata, bodies,
and three search tables. The smoke also exercises empty and partial journals.
Warm startup checks byte identity. The restore test checks the backup and
restored copy by SHA-256 and reads all 300 IDs and exact bodies through the pinned
`messageById`.

Rust coverage is limited to `has_body` on disposable SQLite snapshots. It uses
SQLite rollback journaling with `synchronous=EXTRA`. FTS repair, admission, and
the Morrow checkpoint/journal pipeline run on the separate current JavaScript
copy. The [macOS development ZIP smoke](../desktop-macos/README.md#opt-in-with-the-installed-arm64-bundle)
runs this same harness against the installed AppKit/WKWebView launcher and its
bundled writer.

```sh
cargo test --locked --manifest-path rust/startup-upgrade-fixture/Cargo.toml
cargo clippy --locked --all-targets --manifest-path rust/startup-upgrade-fixture/Cargo.toml -- -D warnings
```

## Isolated upgrade and rollback regression

```sh
node scripts/check-rust-upgrade-rollback.cjs
```

This runs the locked Cargo tests, including the writer subprocess, on synthetic
SQLite files in new temporary directories. The Windows x64 CI startup shard
runs the same command. It needs neither an installed desktop app nor old Git
history. The tests exercise fresh-profile defaults and first writes, legacy body
metadata and search table preservation, termination before and after a commit,
resuming pending rows, and byte-for-byte restore of the legacy database. The
restored copy is readable with the old schema and the stale writer seal is rejected.

For native desktop launches and the pinned legacy JavaScript reader, use the
original smoke script and its installed platform modes. This regression covers
fixture data and the guarded writer. Production installer, update and signing
validation are separate.
