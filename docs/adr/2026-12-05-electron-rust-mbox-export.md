# Optional bundled Rust mboxrd framing

For #989, part of #874, packaged Electron can use a regular helper file staged at `process.resourcesPath/morrow-rust/morrow-mboxrd-frame` (with `.exe` on Windows). Staging is optional and uses the executable built for the target platform and architecture. Automatic lookup requires an absolute resources path and runs only when `MORROW_RUST_MBOXRD_FRAME` is unset.

An explicit `MORROW_RUST_MBOXRD_FRAME` takes precedence in every runtime. An absolute path selects that executable. An empty or relative value selects JavaScript, and a missing, invalid, or failing executable falls back to JavaScript for that export. Missing or inaccessible bundled files also use JavaScript.

The helper only frames original message bodies for Local Folders mboxrd export. JavaScript verifies canonical quoting and round-trip hashes, retains the existing review proof and byte-preserving fallback, and publishes the verified archive with a hard link that cannot overwrite the destination.
