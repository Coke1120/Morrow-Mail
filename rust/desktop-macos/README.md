# macOS Rust desktop fixture

This developer-only host opens Morrow Mail's existing renderer in AppKit/WKWebView. Rust dispatches the read-only Templates call and runs the existing `morrow-template-list` executable against a synthetic mailbox snapshot. Cargo builds the AppKit host as a child executable. It exchanges one JSON request and reply per line with the Rust parent over standard input and output. Closing the window ends that exchange and the parent waits for the host to exit. The Rust parent supplies explicit fixture replies for the shell's startup reads. All mailbox data and settings in this host come from the fixture. Other commands reject with `Unsupported channel`, and subscriptions have no producer in this slice.

## Run locally

From a trusted checkout on macOS with Rust, Node.js and the Xcode Command Line Tools installed:

```sh
node scripts/check-boot-path/feature-catalog.js
cargo build --locked --manifest-path rust/desktop-macos/Cargo.toml --bins
rust/desktop-macos/target/debug/morrow-desktop-macos "$PWD" --smoke
```

Run the same binary without `--smoke` to browse the fixture. Click Templates in the sidebar and choose a row. Close the window to exit. Build both Rust binaries together because the launcher finds the Templates helper beside itself. Keep the Cargo build directory and source checkout in place when running the fixture. Use a logged-in graphical macOS session.

The smoke test clicks the real Templates controls, checks the two rendered rows and the Unicode subject and formatted preview, checks an empty mailbox and both unknown and invalid mailbox responses, and verifies that an oversized request, an unknown read and a write command reject. It closes the native window and checks the Rust helper reply count separately from the shell fixture count. The existing Electron launcher and package configuration still own regular app startup. Native event delivery, additional windows, real profile reads, packaging and WebView2 remain outside this check.
