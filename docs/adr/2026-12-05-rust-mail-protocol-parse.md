# Rust mail protocol parsers

Part of #874.

Add a standalone Rust library for the parsing portion of delivery status reports, server-managed Sieve vacation, and unsubscribe headers. The comparison baseline is Electron's Node host on `rust` at `256f33b03fa794bc790d2d5065066f4adee588bc`.

- **DSN** reads unencoded direct MIME parts, validates a single notification mailbox and delivery-status recipient, and extracts delayed or permanent mailbox-failure evidence. Linking a report to a sent message remains a separate host decision.
- **Sieve** recognizes the vacation editor's quoted, dot-stuffed and UTC-scheduled scripts. Its response parser consumes one CRLF-framed response with byte-counted literals and reports how much of the input it consumed. Providers, TLS, socket deadlines and script changes stay with the host.
- **List headers** normalize display URLs and expose a separate strict DKIM header gate. A returned HTTPS candidate means the original headers are structurally eligible for cryptographic verification. It grants no authority for an unsubscribe request. DKIM signature and body verification, DNS, review, and provider actions stay with the host.

The library forbids unsafe code in its own targets, and its public entry points take in-memory strings or bytes. It uses `mailparse` for the DSN notification address and `url` for WHATWG URL normalization. Parity is measured for the fixtures below. Malformed address recovery and URL normalization across the two parser implementations need broader evidence before any cutover. Electron startup, packaging and provider paths continue to use the existing JavaScript implementation.

## Verification

Install the repo's Node dependencies and fetch the locked Cargo dependencies before running these commands. The differential check runs Cargo offline and compares the Rust example against the existing Node parsers using synthetic input. It opens no mail connections and sends no requests.

```sh
cargo fetch --locked --manifest-path rust/mail-protocol-parse/Cargo.toml
node scripts/check-rust-mail-protocol-parse.cjs
cargo test --locked --all-targets --manifest-path rust/mail-protocol-parse/Cargo.toml
cargo clippy --locked --all-targets --manifest-path rust/mail-protocol-parse/Cargo.toml -- -D warnings
npm run check
```
