# Startup SQLite upgrade fixture (#914)

Run from the repository root on macOS or Linux with Node 24, Git, and Cargo.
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

The Rust binary accepts zero arguments and opens a fixed `fixture.sqlite` in the
script's private directory under this crate's `target/`. It checks the canonical
directory, a marker bound to the fixture's device and inode, and single-link
regular files. It refuses pre-existing SQLite sidecars. The script removes its
test directory when it finishes.

The smoke test checks the column, pending index, and insert/update triggers
against the current JavaScript migration. Rust updates pending IDs in order,
commits at most 64 IDs per batch, and checks the 8 ms budget after each message.
The budget can be exceeded by one SQLite update or a commit. The child waits
after each commit so the harness can read the committed prefix and send
`SIGKILL` before another batch. Restart checks that only pending rows are written,
warm startup checks byte identity, and rollback checks the backup and restored
copy by SHA-256 and reads all 300 IDs and exact bodies through the pinned
`messageById`.

Rust coverage is limited to `has_body` on disposable SQLite snapshots. It uses
SQLite rollback journaling with `synchronous=EXTRA` and tests restart at a
committed boundary. FTS repair, admission, and the Morrow checkpoint/journal
pipeline run on the separate current JavaScript copy. Installed-build
acceptance is outside the fixture's coverage.

```sh
cargo test --locked --manifest-path rust/startup-upgrade-fixture/Cargo.toml
cargo clippy --locked --all-targets --manifest-path rust/startup-upgrade-fixture/Cargo.toml -- -D warnings
```
