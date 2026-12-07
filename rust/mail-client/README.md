# Morrow Mail client policy and IMAP codecs

Standalone slice of #874. The crate takes in-memory inputs and runs without Electron, an account, provider connections, a database, or a system clock.

- **Gmail** checks the profile and IMAP hostname, assigns read costs, and reserves a start time on one caller-owned pacer. The caller owns account keys, the pacing override, the clock, and sleeping. Diagnostics retain only allowlisted operation, reason and status values. The displayed message is rebuilt from fixed copy.
- **Provider HTTP** bounds diagnostic JSON at 16 KiB. Gmail stream mode rejects empty chunks, and the provider stream accepts them. Provider text mode expects the UTF-8 bytes of one string from a test adapter. Supply an absent chunk item for a malformed chunk and the normalized declared length and abort state separately. The host owns stream reads, the 1.5-second deadline, cancellation and the separate success-body path. Rust decodes malformed UTF-8 with replacement. JSON outside serde_json's supported nesting, number or Unicode range produces no diagnostic. The HTTP policy retains only the fixed Graph search marker and returns quota, permission and submission evidence. The host owns URL construction, refresh, request replay and rate-limit state.
- **Retry and checkpoint** take explicit milliseconds and numeric measurements. A Retry-After header is resolved before passing it in, with an optional fallback and previously computed numeric hint. The caller supplies a clock and can inject the host's Date.parse behavior. The bundled parser covers HTTP dates and RFC 3339 timestamps. Checkpoint inputs are finite numeric measurements with zero defaults, and unknown free space is represented by None. SQLite, journal durability, scheduling and retries stay with the host.
- **Gmail sync** decides when a changed search horizon or expired history cursor requires a fresh scan. A pending page can advance only after all offsets have committed. A saved offset beyond the page length is rejected. History page tokens retain the old history ID until the final page. The caller applies data and advances the offset together in a transaction, then persists the completed page checkpoint.
- **IMAP** distinguishes quota from missing mailbox and unsupported search. IMAP error display retains the host's credential redaction, fixed classification messages and bounded fallback. Supply the host's string-valued error fields and Yahoo classification. Verified Gmail diagnostics use the Gmail message path. Rust replaces any half surrogate at the UTF-16 truncation boundary. Disposition decisions consume known mailbox traits, advertised flags and exact matched FETCH rows. The caller owns account hashing, proof capture and checking, UIDVALIDITY, mailbox locks, callbacks before submission, and database changes. Missing flag sets and present empty sets are distinct. The selection observer consumes SELECT or EXAMINE and the first section value of the first tagged or eligible untagged response attribute. The host owns response association, lock release and transport errors. UID codecs cover comma-separated positive 32-bit UIDs in caller order and the warm-folder `cursor + 1:*` search form. A cursor at the UID ceiling produces no range. Sequence-number ranges and UID identity proofs stay with the host.
- **Search dates** accept optional exact `YYYY-MM-DD` strings and treat an empty string like omission. The resolver supplies local midnight, choosing the earlier instant on a fold and advancing by the gap on a skipped midnight. Entirely skipped input days are rejected. The exclusive upper bound advances the local calendar date before resolving to UTC. The caller owns the timezone database and parameterized SQL.

Typed inputs assume the host adapter has already applied field-specific JavaScript coercions. Examples include number conversion for pacing and declared length, truthy hostname fallback, header lookup, and string conversion for IMAP error and flag fields. Optional values distinguish unknown or absent data from zero or empty collections where the source does. Status inputs are integer HTTP values. A future adapter handling wider JavaScript inputs should normalize them at that boundary before using these functions.

## Verification

With the repo's Node dependencies and locked Cargo dependencies available, run:

```sh
node scripts/check-rust-mail-client.cjs
cargo fmt --manifest-path rust/mail-client/Cargo.toml -- --check
cargo test --locked --all-targets --manifest-path rust/mail-client/Cargo.toml
cargo clippy --locked --all-targets --manifest-path rust/mail-client/Cargo.toml -- -D warnings
```

The differential check calls the original Node functions with synthetic responses and compares the locked Rust example offline. Its local date resolver has explicit transitions for the timezone fixtures, while Node uses its timezone database.
