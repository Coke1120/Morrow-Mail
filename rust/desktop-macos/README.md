# macOS Rust desktop fixture

This developer-only host opens Morrow Mail's existing renderer in AppKit/WKWebView. It exchanges JSON lines with the Rust parent. The native host binds each request to its top-level document and window. Rust uses `ipc-dispatcher` and `ipc-bridge` to admit invoke, send and event subscriptions before the fixture handlers run. `desktop-runtime` supplies window sizing. Templates still use the adjacent Rust helper. The fixture reads synthetic data and settings, and unsupported commands reject with `Unsupported channel`.

Open a fixture message in its standalone Reader window, then use **File → Preview Reader as PDF…** to capture that Reader in the existing PDF preview renderer. The PDF window has its own preload, receives the capture once and closes on **Close**, Escape, or Reader shutdown. Saving opens the macOS Save dialog.

## Run locally

From a trusted checkout on macOS with Rust, Node.js and the Xcode Command Line Tools installed:

```sh
node scripts/check-rust-desktop-macos.cjs
```

Run the same binary without `--smoke` to browse the fixture. Click Templates in the sidebar and choose a row. Close the window to exit. Build both Rust binaries together because the launcher finds the Templates helper beside itself. Keep the Cargo build directory and source checkout in place when running the fixture. Use a logged-in graphical macOS session.

The smoke uses the checked-in synthetic profile and launches the real WKWebView. It checks the theme, event delivery and unsubscribe, Templates, Reader and Compose window isolation, Compose close cancellation, and Translate updates. It also renders a Reader capture in the PDF window, rejects an invalid payload and cross-window navigation, and closes the preview through its **Close** button.

To open a development window with a synthetic saved theme, use `--dev-profile` on its own:

```sh
temp_dir=${TMPDIR:-$(getconf DARWIN_USER_TEMP_DIR)}
profile=$(mktemp -d "${temp_dir%/}/morrow-dev-profile-XXXXXX")
printf '%s\n' '{"theme":"dark"}' > "$profile/settings.json"
rust/desktop-macos/target/debug/morrow-desktop-macos "$PWD" --dev-profile "$profile"
```

Use an absolute, direct child of the OS temporary directory named `morrow-dev-profile-*`. The launcher reads `theme` (`light` or `dark`) from a regular `settings.json` up to 4 KiB. Links and invalid settings stop startup. The fixture opens the file read-only.

For the Local Folders sidebar, build the helper and place it beside the host:

```sh
cargo build --locked --manifest-path rust/local-folder-list/Cargo.toml
cp rust/local-folder-list/target/debug/morrow-local-folder-list rust/desktop-macos/target/debug/
python3 scripts/check-native-local-folders.py create
```

Launch with the returned profile as `--dev-profile`. Use only the disposable version-1 SQLite fixture (up to 8 MiB, with no journal sidecars). The sidebar loads folder names and counts through the existing list channel. To assert order, total and unread counts in the real renderer, run `python3 scripts/check-native-local-folders.py stage-renderer SCRATCH_ROOT` and pass that new resource root as the first launch argument. After closing the window, run `python3 scripts/check-native-local-folders.py verify PROFILE SHA256` with the values from `create`.

## Opt in to the startup upgrade fixture

From the repository root on an ARM64 Mac with a logged-in graphical session and Rust 1.89 or newer, run the synthetic setup and native smoke together:

```sh
npm ci --ignore-scripts --no-audit --no-fund
npm rebuild better-sqlite3
node scripts/check-startup-upgrade-rust.js --macos-native
```

The harness builds both crates with `cargo build --locked`. It uses the pinned legacy JS reader to seed 300 messages in a private `rust/startup-upgrade-fixture/target/startup-upgrade-XXXXXX` directory. It checks and hashes the separate `legacy-backup.sqlite` (mode `0400`), copies it to `fixture.sqlite`, and seals that copy with its device and inode. It removes the run directory when finished. The harness launches the source build with:

```sh
rust/desktop-macos/target/debug/morrow-desktop-macos "$PWD" --startup-upgrade-fixture "$fixture_dir" --smoke
```

Use the absolute path to the sealed synthetic run directory for `fixture_dir`. Omit the trailing `--smoke` to browse the fixture shell. This source-launcher mode requires the read-only sibling backup. It runs `rust/startup-upgrade-fixture/target/debug/morrow-startup-upgrade-fixture` from the build's own checkout with the run directory as its working directory and zero arguments. The writer holds a nonblocking exclusive lock on the existing seal through SQLite close and writes only to the disposable copy and its rollback journal. The launcher reports `pending` and `batch` counts, acknowledges each batch, and opens WKWebView after the writer exits successfully. The renderer continues to use the existing shell fixture data.

With `--smoke` and `MORROW_STARTUP_FIXTURE_PRECOMMIT=1`, the harness controls the writer's existing `precommit` and `batch` acknowledgements over stdin/stdout. It kills the writer at those boundaries, checks recovery from the hot journal and the committed prefix, and reruns the native renderer smoke on restart. It also checks missing and writable backups, concurrent writer refusal, warm startup, and exact restore through the pinned JS reader.

## Run a relocated development bundle

Use a trusted checkout on macOS ARM64 with native Node.js, Rust, the Rust standard library copyright files under the toolchain's `share/doc/rustc`, and the Xcode Command Line Tools. Build a local development ZIP and unpack it into an isolated Applications directory:

```sh
install_dir=$(mktemp -d "${TMPDIR%/}/morrow-install-XXXXXX")
npm ci
node rust/desktop-macos/package-dev.js "$install_dir/Morrow-Mail-Rust-Dev-macos-arm64.zip"
mkdir "$install_dir/Applications"
ditto -x -k --rsrc --extattr "$install_dir/Morrow-Mail-Rust-Dev-macos-arm64.zip" "$install_dir/Applications"
```

Open `Morrow Mail Rust Dev.app` from the new Applications directory. The app uses the bundled Rust executables, native WKWebView adapter and renderer resources. The desktop launcher runs without Node.js. The ZIP is for local development and uses a local ad-hoc signature. It has no Developer ID signature or notarization. Use `ditto` to unpack it so the adapter signature is preserved. Project, renderer and Rust third-party notices are in `Contents/Resources/licenses`.

From any working directory, run the bundled executable with no arguments to browse the fixture, pass `--smoke` to run the native checks, or pass `--dev-profile "$profile"` for the synthetic theme and optional Local Folders archive. The ZIP includes the Local Folders helper. The bundle supplies the default resource root. An explicit root still overrides it.

### Check MCP from the installed ARM64 bundle

Run the bundled native stdio adapter in `Contents/MacOS/morrow-mcp-native` directly without Node.js.
Data operations require an existing grant, private `--token-file` (mode `0600`), `--installation <UUID>`,
and a running compatible loopback bridge on `127.0.0.1:47831`.

Verify the packaged ARM64 bundle (executable, Cargo licenses, `otool -L`, and zero-Node `PATH=""` MCP protocol session):

```sh
node scripts/check-rust-macos-package-mcp.cjs
```

Or run the full native MCP parity suite directly against the extracted binary:

```sh
node scripts/check-rust-morrow-mcp-native.cjs "$install_dir/Applications/Morrow Mail Rust Dev.app/Contents/MacOS/morrow-mcp-native"
```

### Opt in with the installed ARM64 bundle

```sh
"$install_dir/Applications/Morrow Mail Rust Dev.app/Contents/MacOS/morrow-desktop-macos" \
  --startup-upgrade-fixture "$fixture_dir" --smoke
```

Use a sealed synthetic run directory named `morrow-startup-upgrade-XXXXXX`, with six ASCII letters or digits in place of `XXXXXX`. It must be a private, canonical direct child of the macOS per-user temporary directory. The launcher and bundled writer both resolve that parent via `/usr/bin/getconf DARWIN_USER_TEMP_DIR` with an empty environment. The directory requires the sealed `fixture.sqlite` copy and a separate read-only `legacy-backup.sqlite` (mode `0400`). Omit `--smoke` to browse the synthetic shell after the upgrade. The smoke handshake requires both `--smoke` and `MORROW_STARTUP_FIXTURE_PRECOMMIT=1`.

After installing the Node dependencies above, reproduce the installed acceptance run from the repository root:

```sh
node scripts/check-startup-upgrade-rust.js --macos-installed
```

The harness builds the development ZIP, extracts it with `ditto` into a private Applications directory and launches from outside the checkout. It seeds the same 300-message synthetic legacy corpus and checks ordinary smoke, explicit upgrade and warm startup in AppKit/WKWebView. It interrupts the bundled writer before and after COMMIT, checks lock and path refusals, and verifies the backup SHA-256 and all restored bodies through the pinned legacy reader. The run directory and its extracted bundle are removed on exit.

## Read-only Reader ZIP preview

From an isolated development build, run the synthetic ZIP check:

```sh
python3 scripts/check-native-zip-reader.py rust/desktop-macos/target/debug/morrow-desktop-macos
```

The check opens the native Reader, clicks **Preview catalog.zip**, and expects
`docs/聯絡表.csv` and `4` in the ZIP directory. Wait for **ZIP Reader PASS**
in the Reader title, then close the native windows and check the SHA-256
receipt. The script uses disposable copies of the assets and mailbox.

The development snapshot can include an optional `zip_attachments` table
with `account_id`, `email_id`, `attachment_id`, `filename` and `data` (BLOB).
The native preview reads the bound attachment from this snapshot and returns
entry paths and sizes. The existing 8 MiB SQLite snapshot limit also applies
to snapshots holding ZIP bytes.


### Open a checkpointed synthetic mailbox

Pass `--isolated-mail-profile DIRECTORY` to the packaged launcher. Use an
absolute `morrow-dev-profile-*` child of the OS temporary directory containing
a stopped synthetic mailbox's `mail.sqlite`. The existing Mail list and Reader
show complete plain-text bodies from `INBOX` for synthetic accounts named
`<account-id>@example.invalid`. The source files are opened read-only.
A nonempty active or rotated journal produces a Mail status message asking for
replay. Unsafe paths, SQLite sidecars and an inconsistent checkpoint also
produce a Mail status message. Use a fresh checkpoint before trying again.
Launching without arguments continues to show the development demo.

### Hand off a running Electron development mailbox

Start the Electron checkout with a disposable `morrow-dev-profile-*` directory
directly under the OS temporary directory. Use synthetic accounts whose
addresses are `<account-id>@example.invalid`. Set `profile` to the absolute
path of that existing directory as spelled under `$TMPDIR` on macOS. All
profile paths must resolve to the same directory and the secrets store must be
in memory. Invalid settings stop startup before Electron opens the mailbox.

```sh
(
  : "${profile:?Set profile to the disposable directory first}"
  MORROW_MAIL_DIR="$profile" MORROW_USER_DATA="$profile" MORROW_AI_CONFIG_DIR="$profile" \
    MORROW_MAIL_SECRETS=memory MORROW_DEV_CHECKPOINT_ON_QUIT=1 \
    npm start -- --user-data-dir="$profile"
)
```

Quit normally and wait for the process to exit with the
`morrow-dev-checkpoint-ready` log line. The existing checkpoint folds committed
journal entries into `mail.sqlite` before Electron closes its working copy.
Then open the same directory with `--isolated-mail-profile`. Close the native
reader before reopening the directory in Electron. If Electron was interrupted
or the checkpoint failed, reopen it with the same command so it can replay its
journal, then quit normally and wait for a new receipt. Keep the mailbox and
its journal files together throughout. Use this path only for the synthetic
Inbox supported by the Rust development launcher, including its 8 MiB limit.
