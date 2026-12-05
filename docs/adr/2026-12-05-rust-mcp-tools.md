# Exercise Rust MCP tool discovery and calls with synthetic data

Status: Proposed. [Migration tracker #874](https://github.com/Coke1120/Morrow-Mail/issues/874).

The standalone `morrow-mcp-synthetic` preview accepts newline-delimited
JSON-RPC over stdio. It negotiates the same protocol versions as the Node
adapter and requires the initialized notification before discovery or calls.
Its tool list matches a fixture grant limited to `bridge.describe` and
`health.get`. The synthetic mailbox can be queried for sync and cache health.
An out-of-scope mailbox returns the bridge's forbidden error shape. The server
uses compiled-in fixture data and accepts no endpoint, credential, or profile
configuration.

The existing protocol helper, packages and Node adapter keep their current
entry points. Live grants, transport, cancellation of in-flight bridge calls,
and mailbox operations remain with the Node adapter. The preview responds to
each request synchronously and is for protocol verification only. Its JSON
parser rejects unpaired UTF-16 surrogate escapes, which the Node parser can
represent as strings.

```sh
cargo build --release --locked --manifest-path rust/mcp-initialize/stdio/Cargo.toml
node scripts/check-mcp-rust.js
cargo test --locked --manifest-path rust/mcp-initialize/stdio/Cargo.toml
cargo clippy --locked --manifest-path rust/mcp-initialize/stdio/Cargo.toml --all-targets -- -D warnings
```

The check drives both executables over pipes. It routes the Node launcher's
existing bridge request to a test-only HTTP server on an ephemeral loopback
port and gives the Rust executable an empty PATH. It compares the wire
schemas, JSON-RPC errors, and decoded JSON tool content across all supported
versions and an unsupported one. Object key order and the synthetic
transport request UUID are immaterial. The check uses no Morrow profile or
provider connection.
