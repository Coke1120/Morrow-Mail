# Opt-in dispatcher and shared runtime core for bundled desktop IPC

Part of [#874](https://github.com/Coke1120/Morrow-Mail/issues/874). The dispatcher reuses the [typed preload registry](ADR-rust-ipc-bridge.md) and resolves admitted channels to their existing handler owners. Main, Reader, Compose and Translate share the renderer preload. AI Setup and Receipt PDF admit only their dedicated methods. Existing handlers retain feature permissions, sender-dependent replies and business validation.

## Adapter and transport boundary

The opt-in [Electron adapter](../../host/ipc-rust-dispatch.js) binds once per authenticated top-level document. The host supplies a trusted role, a current-document check, an exact sender/frame check, and existing handler callbacks for each owner. Give callbacks the same gates they have in Electron today. The host disposes the binding on navigation or destruction and directs events only to the intended document's adapter. Startup and preload registration stay with the current runtime.

Build the standalone decision process with `cargo build --locked --manifest-path rust/ipc-dispatcher/Cargo.toml`. Its standard input and output carry one JSON request/reply per line. The adapter accepts the host's `decide` function for that transport. The host owns process lifetime and deadlines. Routing sends only a channel, role, direction and argument shape. Original payloads and replies stay with their handlers. Generic requests accept the preload's single argument, including undefined. The adapter also checks dedicated no-argument calls, acknowledgement shapes and selected string or object arguments. Feature handlers continue to enforce domain rules.

The existing `host/ipc.js` forwards feature-specific replies and transport rejections. The adapter preserves them, including binary PDF data and errors with extra fields. A migrated handler can explicitly normalize a public standard error through `normalizeRustIpcError` using the registry's defaults.

## Shared S3 cross-platform bridge core (`ipc-dispatcher` + `desktop-runtime`)

To eliminate platform drift between `rust/desktop-macos/src/live.rs` and `rust/desktop-windows/src/live.rs` while keeping `#![forbid(unsafe_code)]`, zero new `Cargo.toml` manifests, and zero external process spawns:

- **27-Event Hub (`morrow_ipc_dispatcher::event_bus`)**: Manages per-document bindings (`DocumentId`), subscription allowlisting across all 27 `EventChannel` channels (`Surface::Renderer` only; `AiSetup` and `ReceiptPdf` denied), per-registration `SubscriptionId` disposers, automatic subscription/queue clearing on `navigate_document` and `dispose_document`, and bounded (`MAX_EVENT_QUEUE = 1024`) FIFO delivery queues.
- **15 Dedicated Renderer Methods & Window/Table/Checklist Policies (`morrow_ipc_dispatcher::dedicated` + `morrow_desktop_runtime`)**: Validates `host:updateStartupReady`, `host:updatePrepared`, `app:quitScheduledShown`, `app:quitScheduledChoice`, `compose:allowClose`, `reader:arrangePair`, `translate:open`/`pullSeed`/`report`, `compose:open`/`pullSeed`/`setTitle`, `reader:open`/`pullSeed`, and `mail:openEmail` (`bindReaderLocalLink: true`), alongside shared `desktop-runtime` state machines and pure policies in `reader_window`, `compose_window`, `translate_window`, `quit`, `mail_list_table` (`mail-list:copyAsTable`), and `private_checklist` (`reader:privateChecklist`).
- **Credential-Free Domain Router & Converged Envelopes (`morrow_ipc_dispatcher::domain`)**: Classifies every `InvokeChannel` into credential-free vs. credentialed/provider-write policies (keeping OAuth, `mail:send`, `mail:delete`, `host:aiTest`, and `bot:mintGrant` closed until Gate 5 / `SEC-07`), provides canonical `{ "success": true, "data": ... }` / `ErrorEnvelope` helpers and setting channel maps, and pins shared contracts for the previously drifted `mail:listTemplates`, `mail:previewAttachmentData`, and `bot:getAccess` channels.

Run `node scripts/check-rust-ipc-dispatcher.cjs` and `node scripts/check-rust-desktop-runtime.cjs` to exercise the compiled Rust router, event bus, and host parity fixtures against the bundled preloads and Electron handlers.
