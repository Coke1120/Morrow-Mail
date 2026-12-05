# Standalone Rust bot-call client

**Status:** Proposed

The desktop Rust migration needs a client that can call the existing bridge without a Node runtime. Ship the client as a standalone, opt-in crate at `rust/bot-call/`. The installed application and existing Node CLI continue to use their current entry points.

The Rust binary posts the same versioned JSON envelope and Serve capability marker to the path defined in `host/bot/constants.js` (`/api/bot/v1/call`). It verifies HTTPS certificates and hostnames with rustls and permits HTTP to IPv4 loopback for local calls. It takes the bearer token from a single-line file, makes one request with the operation's deadline, and rejects redirects before reading their bodies. The host catalog remains authoritative for request limits and operations requiring a caller-supplied UUID.

Build with `cargo build --locked --manifest-path rust/bot-call/Cargo.toml`. The binary accepts the flags documented for `scripts/morrow-bot-call.js`. Run `node scripts/check-bot-call-rust.cjs` to compare request contents, exit codes and bridge replies against Node using synthetic tokens and an ephemeral loopback HTTP server. JSON is compared by value because the clients serialize independently. The Rust port rejects even empty query and fragment delimiters on the endpoint. For an oversized response, it reports the size limit directly. Node can report an interrupted response when destroying the oversized stream.
