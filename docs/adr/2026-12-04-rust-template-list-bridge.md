# Rust bridge for listing saved email templates

The Templates page uses `call("mail:listTemplates", { accountId })` through
the existing `window.morrow.invoke` preload. The first-party Compose picker
uses the same contract. Electron verifies the sender and owns the live SQLite
connection, mailbox validation, row selection and SQLite ordering
(`name COLLATE NOCASE, id`). It captures the result before any asynchronous
work. The Rust helper accepts that snapshot over stdin and encodes the existing
reply on stdout. It receives the selected mailbox's template rows, including
their subjects and formatted bodies, but no account ID, profile path or secrets.
The helper has no profile access in its implementation.

JavaScript remains the default. Use only a local helper built from this
checkout with the explicit absolute-path `MORROW_TEMPLATE_LIST_RUST` setting.
The host starts it directly with an empty environment, permits one outstanding
Rust call, and bounds its input, output and lifetime. Unavailable or failed
helpers return the JavaScript reply from the already captured snapshot. Save
and delete continue through the existing Electron handlers.

## Parity matrix

The acceptance fixture checks each backend against the same expected contract
through the real renderer, sandboxed preload and Electron host IPC. A test
observer also compares each successful Rust process reply so passing through
the JavaScript fallback cannot mask a Rust mismatch.

| Scenario | Existing renderer and IPC behavior |
| --- | --- |
| Populated mailbox | `{ success: true, data: [{ id, name, subject, htmlBody }, …] }`. Names sort case-insensitively in SQLite and formatting and Unicode survive. The Templates page lists rows and previews the selected formatted body. |
| Another connected mailbox with no templates | `{ success: true, data: [] }`. Rows belong only to the requested mailbox. |
| Unknown, absent, non-string or overlong mailbox ID | `{ success: false, error: { code: "template_mailbox", message: "Choose a connected mailbox for templates.", status: 0, retryable: false } }`. |
| Storage unavailable | `mail_not_ready` takes precedence over mailbox validation. The Templates page shows the same error message. The fixture forces the readiness predicate because the shell normally attaches after startup admission. |
| Rust helper missing | Identical successful IPC reply via JavaScript. |

Run locally after installing dependencies. Electron needs its own native SQLite
module build.

```sh
npm ci
npx electron-rebuild -f -w better-sqlite3
cargo build --release --locked --manifest-path rust/template-list/Cargo.toml
node scripts/check-template-list-rust.cjs
```

This slice verifies the main Templates page on macOS ARM64 using isolated
profiles and synthetic records. The dedicated Compose picker, remaining
invokes and events, window lifecycle, native WebView hosts, Windows runtime,
and packaged execution still need parity evidence under #874.
