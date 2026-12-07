# Keep the optional Rust inbox rule matcher behind the IMAP planner

Migration tracker [#874](https://github.com/Coke1120/Morrow-Mail/issues/874), slice [#891](https://github.com/Coke1120/Morrow-Mail/issues/891).

Incremental IMAP inbox sync calls `runImapPlan`, which uses `planImap` to select matching rules before applying any action. Set `MORROW_RUST_INBOX_RULE_MATCH` to the absolute path of a locally built helper to evaluate the ordered batch in Rust. The default is JavaScript. The planner continues to handle enabled rules, UID cutoffs, ordering and action selection in JavaScript.

The host normalizes message fields and condition strings with the existing JavaScript coercion and lowercasing. This preserves aliases, array and JSON recipient handling, as well as JavaScript's Unicode casing. It sends only fields selected by a condition and attachment-presence booleans. The Rust process evaluates substring and attachment conditions and returns a versioned bitmap, with one bit per message and rule pair. It receives no account configuration, credentials, UIDs, action definitions or inherited environment. The host uses the JavaScript matcher for an oversized batch, unrepresentable UTF-16 input, invalid output, timeout, or unavailable binary.

The opt-in path starts at most one synchronous helper per batch to preserve the planner's synchronous contract. Input is capped at 512 KiB, output at 10,000 decisions, and the process timeout is 100 ms. Process startup outweighs the compute savings at the current production page sizes. The larger synthetic batch is a measurement of the matching seam, outside the current IMAP page size. A one-time macOS launch delay can cause fallback on a freshly linked executable.

```sh
cargo build --locked --release --manifest-path rust/inbox-rule-match/Cargo.toml
node scripts/check-inbox-rules-rust.js "$PWD/rust/inbox-rule-match/target/release/morrow-inbox-rule-match"
```

Apple Silicon macOS sample, 20 warm runs per path. Timings include the native process launch and request encoding.

| Messages × rules | JavaScript median | Rust path median |
| --- | ---: | ---: |
| 1 × 1 | 0.004 ms | 1.593 ms |
| 20 × 24 | 0.308 ms | 1.686 ms |
| 30 × 100 | 0.682 ms | 1.818 ms |
| 100 × 100 | 7.342 ms | 2.383 ms |

The smoke test exercises the production planner, observes the actual Rust bitmap, and compares plans for synthetic mails. Windows, authenticated sync and packaged application startup remain outside this verification.
