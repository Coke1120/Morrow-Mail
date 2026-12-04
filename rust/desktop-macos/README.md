# macOS Rust desktop fixture

This developer-only host opens Morrow Mail's existing renderer in AppKit/WKWebView. Rust dispatches the read-only Templates call and runs the existing `morrow-template-list` executable against a synthetic mailbox snapshot. Cargo builds the AppKit host as a child executable. It exchanges one JSON request and reply per line with the Rust parent over standard input and output. Closing the window ends that exchange and the parent waits for the host to exit. The Rust parent supplies explicit fixture replies for the shell's startup reads. All mailbox data and settings in this host come from the fixture. Other commands reject with `Unsupported channel`.

The fixture emits one synthetic `mail:syncStatus` event alongside each `mail:getSyncStatus` read. The reply keeps its existing shape, and the native host separately delivers the event to `morrow.on` listeners in the trusted document. Each subscription returns its own unsubscribe function. Closing the window releases the WebView and its document-scoped listeners.

## Run locally

From a trusted checkout on macOS with Rust, Node.js and the Xcode Command Line Tools installed:

```sh
node scripts/check-boot-path/feature-catalog.js
cargo build --locked --manifest-path rust/desktop-macos/Cargo.toml --bins
rust/desktop-macos/target/debug/morrow-desktop-macos "$PWD" --smoke
```

Run the same binary without `--smoke` to browse the fixture. Click Templates in the sidebar and choose a row. Close the window to exit. Build both Rust binaries together because the launcher finds the Templates helper beside itself. Keep the Cargo build directory and source checkout in place when running the fixture. Use a logged-in graphical macOS session.

The smoke test reads the saved theme from the checked-in synthetic `rust/desktop-fixture/profile/settings.json`. It checks that the renderer applies the theme, that theme writes are rejected, and that sync events and unsubscribes reach the renderer. It clicks the real Templates controls, checks the two rows, Unicode subject and formatted preview, and verifies the existing mailbox and bridge errors. It closes the native window and checks the Rust helper reply count separately from the shell fixture count. The existing Electron launcher and package configuration still own regular app startup.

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

## Run a relocated development bundle

Use a trusted checkout on macOS ARM64 with native Node.js, Rust, the Rust standard library copyright files under the toolchain's `share/doc/rustc`, and the Xcode Command Line Tools. Build a local development ZIP and unpack it into an isolated Applications directory:

```sh
install_dir=$(mktemp -d "${TMPDIR%/}/morrow-install-XXXXXX")
node rust/desktop-macos/package-dev.js "$install_dir/Morrow-Mail-Rust-Dev-macos-arm64.zip"
mkdir "$install_dir/Applications"
ditto -x -k "$install_dir/Morrow-Mail-Rust-Dev-macos-arm64.zip" "$install_dir/Applications"
```

Open `Morrow Mail Rust Dev.app` from the new Applications directory. The app uses the bundled Rust executables, native WKWebView adapter and renderer resources. Node.js is a build dependency only. The ZIP is for local development and has no Developer ID signature or notarization. Project, renderer and Rust third-party notices are in `Contents/Resources/licenses`.

From any working directory, run the bundled executable with no arguments to browse the fixture, pass `--smoke` to run the native checks, or pass `--dev-profile "$profile"` for the synthetic theme and optional Local Folders archive. The ZIP includes the Local Folders helper. The bundle supplies the default resource root. An explicit root still overrides it.
