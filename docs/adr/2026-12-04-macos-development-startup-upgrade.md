# Bound startup upgrade in the macOS ARM64 development ZIP

[Issue #936](https://github.com/Coke1120/Morrow-Mail/issues/936)

The development packager ships the existing SQLite fixture writer and its
licenses. Explicit startup upgrade invokes the fixed writer in
`Contents/MacOS` with zero arguments and a cleared environment. The existing
acknowledgement handshake is available in launcher smoke mode. AppKit starts
after the writer exits successfully.

The installed launcher and writer each require a private canonical
`morrow-startup-upgrade-XXXXXX` direct child of the macOS per-user temporary
directory. Each resolves the parent with the absolute system `getconf` and
an empty environment. Both check the separate `0400` backup. The writer uses
the same sealed copy, exclusive lock and rollback journal checks as the
checkout writer, whose run directory is under the canonical crate target.

The [installed smoke command](../../rust/desktop-macos/README.md#opt-in-with-the-installed-arm64-bundle)
extracts the local development ZIP and uses the pinned synthetic legacy
reader to verify interruption, resume and restore.
