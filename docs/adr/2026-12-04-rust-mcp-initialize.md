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

The same helper handles an admitted `ping` via `--ping` with empty stdin. It
returns the empty result object. JavaScript keeps the existing request and
notification checks, lifecycle behavior, error responses and response framing.
No request parameters, IDs or token data are passed to the helper. JavaScript
returns the same empty object if the executable fails or replies with anything
other than `{}`, including the output of an older initialize-only helper.
Opting in starts a bounded child process for each valid ping, so the default
JavaScript response remains cheaper.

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
first valid `initialize` response. It also verifies ping before, during and
after initialization, malformed parameters and silent notifications, observes
the actual helper inputs and exits, and records ping round-trip latency. The
existing MCP suite separately checks a real stdio client listing the tools
allowed by a synthetic grant through the actual local HTTP bridge. The helper
is neither built nor bundled by default.

## Native development packages

The macOS ZIP and Windows staging/NSIS package place the existing standalone
`morrow-mcp.cjs` entry beside the Rust protocol helper. Only these development
bundles enable sibling lookup. An explicit `MORROW_RUST_MCP_INITIALIZE` still takes
precedence. Without a usable helper the adapter returns the existing JavaScript
results. The bundled helper has a one-second deadline to allow for cold launch.
Explicit overrides retain the 250 ms deadline. The adapter requires Node.js 20+. It still delegates
data operations to the existing authenticated loopback bridge.

Run `node scripts/check-mcp.js --native-adapter <installed-morrow-mcp.cjs>` with
Node.js 24 and the checkout dependencies. It observes the real helper invocations,
compares the missing-helper responses, and checks discovery and isolation with a
disposable grant. Use only a development install and keep loopback port 47831
free for the synthetic bridge.
