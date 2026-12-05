# Mail engine policies

This crate owns the discovery probe order and endpoint selection, IMAP IDLE
timing and reconnect state, provider request construction and retry decisions,
and per-account queue and action receipt decisions.

The caller supplies DNS and HTTP lookups, presets for known or MX profiles,
socket events and timers, credential and account checks, and the durable action
journal. Provider adapters own URL routing, Gmail source verification, database
updates and provider writes. The desktop currently runs the Node adapters.

From the repository root:

```sh
cargo test --manifest-path rust/mail-engine/Cargo.toml --locked
node scripts/check-rust-mail-engine.cjs
```

The parity runner compiles the example and compares its results with the Node
host on synthetic fixtures. It sends no mail and uses no live accounts.
