# Verify opt-in Rust MCP protocol negotiation

Status: Proposed. [Migration tracker #874](https://github.com/Coke1120/Morrow-Mail/issues/874).

The stdio adapter negotiates the protocol version during `initialize`, before
it reads a token or contacts the mail bridge. Use this handshake as a first
independent Rust slice. The adapter supplies its ordered supported versions and
writes only the requested version to the helper's stdin. The dependency-free
Safe Rust helper returns the requested version if supported or the first
supported version otherwise.

JavaScript remains the default and retains request validation, lifecycle,
server metadata, instructions, token handling, tool discovery and tool calls.
A developer can set `MORROW_RUST_MCP_INITIALIZE` to the absolute path of a
trusted local executable. The child receives an empty environment. It has a
250 ms deadline and bounded output. A missing or failed executable, unexpected
output, or relative path uses the existing JavaScript result.

## Local verification

```sh
cargo build --release --locked --manifest-path rust/mcp-initialize/Cargo.toml
node scripts/check-mcp-initialize-rust.js
npm run test:mcp
```

The differential command starts the real stdio adapter in JavaScript, Rust and
missing-binary modes. It compares initialization for all three supported
versions and an unsupported one, checks the early discovery, invalid init,
repeat init and missing-token errors, and measures cold startup through the
first valid `initialize` response. The existing MCP suite separately checks a
real stdio client listing the tools allowed by a synthetic grant through the
actual local HTTP bridge. The helper is neither built nor bundled by default.
