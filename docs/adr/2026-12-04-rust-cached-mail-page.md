# Opt-in Rust cached mail pages

The Electron host can use a Safe Rust SQLite reader for date-sorted cached pages in a single account folder. The existing `mail:listFromCache` channel and renderer are used end to end. JavaScript still resolves folders, computes the list summary and cursor, and shapes rows for the renderer. Both readers execute the same host-built statement with bound parameters. The Rust helper opens the current working database read-only so it can see committed changes before checkpointing.

The default stays on the host's existing JavaScript SQLite connection. An absolute `MORROW_CACHED_MAIL_PAGE_RUST` path enables the experimental reader. Aggregates, filtered views, other sorts, and reveal requests continue on the existing path. The host falls back when the helper is unavailable, busy, times out, or returns invalid output. If the database changes or reopens during the read, the host recomputes the whole page on its current connection.

On a development checkout with Electron's native dependencies installed, build and run the synthetic renderer check:

```sh
cargo build --release --locked --manifest-path rust/cached-mail-page/Cargo.toml
MORROW_CACHED_MAIL_PAGE_RUST="$PWD/rust/cached-mail-page/target/release/morrow-cached-mail-page" \
  node_modules/.bin/electron scripts/check-mail-retrieval-electron.cjs
```

The check compares full IPC replies, verifies the renderer uses the helper, and reports warm-cache latency for 20 alternating 200-message requests per backend. The Rust timing includes process startup and reply serialization.
