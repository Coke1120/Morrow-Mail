# Opt-in Rust date projection for Outlook calendar reads

On the `calendar:list` read path, each successful Outlook calendar event page
can project its start and end dates with a local Rust helper. Set
`MORROW_RUST_CALENDAR_DATES` to the absolute path of a locally built helper to
try it. JavaScript handles dates by default. The helper receives only date
strings, flags for UTC and all-day events, and their order within a page. The
host retains pagination, filtering, event metadata, calendar coverage and
provider errors. The provider's page order is preserved, including when it is
not chronological.

The helper preserves the date-only start and exclusive end of all-day events,
explicit offsets and floating local times. For UTC times it retains the
existing suffix and fractional-second rules. The host permits one child at a
time, uses an empty environment, and caps each call at 300 ms and 256 KiB of
input and output. An unavailable, incompatible or busy helper, or a page
outside its input limits, uses the existing JavaScript path. The host
rechecks the current mailbox connection after the helper returns.

```sh
npm ci
cargo build --release --locked --manifest-path rust/calendar-dates/Cargo.toml
node scripts/check-calendar-dates-rust.js
```

The check runs the production Electron host handler in Node with real SQLite
and the compiled helper. It uses synthetic Graph responses and in-memory
secrets. On macOS ARM64, 25 paired runs of a two-page listing with 105 events
had a median of 1.49 ms in JavaScript and 5.49 ms with the opt-in helper,
including its two process launches. The measurements cover local processing
and fixture transport only. The result supports keeping JavaScript as default.
