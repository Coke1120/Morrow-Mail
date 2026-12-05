# Bot and MCP wire contracts

This crate provides request construction, response verification, bounded JSON-RPC
frames and batch receipt handling for a native MCP adapter. It uses the
existing Bot operation and error catalog. The HTTP bridge remains responsible
for authenticating credentials and authorizing operations.

Callers supply a token read from an owner-private regular file, retain the
same installation and UUID for the request, and send one loopback request
without redirecting or automatically retrying. The request's authorization
value is sensitive and must stay out of logs. For a batch, use
`Batch::prepare_next` to check the credential before each submission and
`Batch::record` to consume that call's verified reply or transport failure.

The crate is a library. The existing Node entry points still own stdio session
lifecycle, tool discovery, token-file I/O and the live transport. The
differential checks compare decoded JSON. Rust rejects lone UTF-16 surrogate
escapes and serializes numbers using serde_json. Those representations may
differ at exact byte limits.

```sh
cargo test --locked --manifest-path rust/bot-mcp-parity/Cargo.toml
node scripts/check-rust-bot-mcp.cjs
```
