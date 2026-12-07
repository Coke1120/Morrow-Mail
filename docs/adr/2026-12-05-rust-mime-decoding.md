# Opt-in Rust MIME decoding

Part of [#874](https://github.com/Coke1120/Morrow-Mail/issues/874). The standalone
`morrow-mime-decode` binary handles a bounded charset conversion and RFC 2047
encoded-word slice. The existing Gmail part decoder and MIME source diagnostics
reach the optional helper through `mime-decoding.decode`. The explicit
`mime-decoding.decodeHeader` entry handles standalone header values. MailParser,
IMAP envelope parsing, Content-Type parameters and multipart handling continue
using their existing parsers.

Set `MORROW_RUST_MIME_DECODE` to the absolute path of a trusted local build to
opt in. With the variable unset, JavaScript handles every request. There is no
packaged executable lookup. The synchronous bridge keeps the existing decoder's
return type. It gives the child a 200 ms deadline, a cleared environment and
bounded output. Mail bytes travel over stdin and decoded text over stdout.
Neither side emits mail content as diagnostics.

The protocol takes `body <charset>` or `header` and reads up to 256 KiB from
stdin. A successful result starts with `MD1:`, followed by the body loss flag
(`0` or `1`) and the UTF-8 text. UTF-8 bodies strip one leading BOM and keep
literal replacement characters distinct from malformed bytes. As in libmime,
ISO-8859-1 labels map to Windows-1252. Undefined Windows-1252 bytes produce
replacement characters with the loss flag set. The header path decodes Q and
Base64 words, including adjacent words with bytes split across the same charset
and transfer encoding. Other charsets, unhandled header syntax, oversized input
and failures in the helper use the JavaScript decoder.

Build and compare against the existing decoders with synthetic mail:

```sh
cargo build --locked --release --manifest-path rust/mime-decode/Cargo.toml
cargo test --locked --manifest-path rust/mime-decode/Cargo.toml
cargo clippy --locked --manifest-path rust/mime-decode/Cargo.toml --all-targets -- -D warnings
node scripts/check-mime-decode-rust.js
```

Keep opt-in until the Windows binary and representative mail workloads have
been checked. The per-call process startup cost needs measurement before any
default cutover.

## Packaged Electron

The packaging follow-up uses the bundled executable by default in macOS and
Windows x64 packages. The source checkout keeps the opt-in behavior. An empty
`MORROW_RUST_MIME_DECODE` disables the helper, and an absolute executable
path overrides the bundled path. See [Packaging](../PACKAGING.md) for the ZIP
smoke check and the synchronous latency comparison. Windows packaging and
the impact of per-call process startup remain rollout review points.
