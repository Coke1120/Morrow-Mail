# Bound startup upgrade in the Windows x64 development installer

The opt-in NSIS package includes the existing Rust writer. An explicit launch
uses the packaged resources and the adjacent writer with zero arguments. The
launcher acknowledges progress and starts WebView2 after the writer exits
successfully. Smoke mode can pass the acknowledgement handshake to the harness.

The writer uses a six-character `morrow-startup-upgrade-XXXXXX` child of the
Windows LocalAppData known folder's `Temp` directory. The NTFS fixture assumes
the current user's temporary directory and its inherited access controls are
trusted. The harness checks for local NTFS. Both processes keep no-follow
directory handles open without delete sharing. The writer seals the opened
volume and file IDs, including the independent read-only backup and the marker
itself. The marker lock outlives the SQLite connection.

SQLite's bundled Windows VFS reopens the database and rollback journal by path.
The writer holds both validated handles without delete sharing for the entire
connection. Exclusive locking makes initial hot recovery clear the journal in
place before `journal_mode = TRUNCATE` can take effect. Subsequent commits use
`TRUNCATE` with `synchronous = EXTRA`. Empty WAL and SHM names stay pinned
against writes and deletion, and the Windows VFS treats them as absent.

[Installed Windows smoke instructions](../../rust/desktop-windows/installer/README.md#exercise-a-synthetic-startup-upgrade)
