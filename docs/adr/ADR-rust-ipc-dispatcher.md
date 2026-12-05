# Opt-in dispatcher for bundled desktop IPC

Part of [#874](https://github.com/Coke1120/Morrow-Mail/issues/874). The dispatcher reuses the [typed preload registry](ADR-rust-ipc-bridge.md) and resolves admitted channels to their existing handler owners. Main, Reader, Compose and Translate share the renderer preload. AI Setup and Receipt PDF admit only their dedicated methods. Existing handlers retain feature permissions, sender-dependent replies and business validation.

The opt-in [Electron adapter](../../host/ipc-rust-dispatch.js) binds once per authenticated top-level document. The host supplies a trusted role, a current-document check, an exact sender/frame check, and existing handler callbacks for each owner. Give callbacks the same gates they have in Electron today. The host disposes the binding on navigation or destruction and directs events only to the intended document's adapter. Startup and preload registration stay with the current runtime.

Build the standalone decision process with `cargo build --locked --manifest-path rust/ipc-dispatcher/Cargo.toml`. Its standard input and output carry one JSON request/reply per line. The adapter accepts the host's `decide` function for that transport. The host owns process lifetime and deadlines. Routing sends only a channel, role, direction and argument shape. Original payloads and replies stay with their handlers. Generic requests accept the preload's single argument, including undefined. The adapter also checks dedicated no-argument calls, acknowledgement shapes and selected string or object arguments. Feature handlers continue to enforce domain rules.

The existing `host/ipc.js` forwards feature-specific replies and transport rejections. The adapter preserves them, including binary PDF data and errors with extra fields. A migrated handler can explicitly normalize a public standard error through `normalizeRustIpcError` using the registry's defaults.

Run `node scripts/check-rust-ipc-dispatcher.cjs` to exercise the compiled Rust router through the adapter and compare it with the bundled preloads and Electron handler ownership.
