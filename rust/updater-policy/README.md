# Morrow Mail updater policy

This standalone crate implements the pure policy used by the signed macOS
updater. It covers the bundled Ed25519 trust root, signed manifests and version
ordering, download source and request rules, shutdown admission and renderer
approval, and launcher path, permissions, and startup receipt checks.

The Electron host still runs the updater. A future Rust caller must obtain
filesystem metadata, sender identity, and other observations from the trusted
host. It must also perform native quarantine, bundle assessment, process
handoff, and rollback checks before replacing an app.

From the repository root:

```sh
cargo test --locked --all-targets --manifest-path rust/updater-policy/Cargo.toml
node scripts/check-rust-updater-policy.cjs
```

Run Cargo first to populate its dependency cache. The parity script invokes the
Rust example offline and compares it with the Node host using synthetic data
and ephemeral Ed25519 keys. It does not download a release or install an update.
