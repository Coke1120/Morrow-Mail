# Safe Rust receipt document and local message link contracts

The existing receipt uses Chromium to turn a bounded, inert HTML document into the PDF that the preview and save flow share. The independent `morrow-receipt-pdf` crate ports the document model, escaping, CSS layout and serialization. Its HTML input is a stream of decoded tokenizer events. The differential check uses the existing htmlparser2 tokenizer so malformed markup and entity decoding follow the same rules in both paths. Chromium still handles font fallback, layout and PDF encoding.

The crate also models preview window options, resource and frame admission, and the PDF size limit. It reuses the Rust IPC registry for the four preview preload methods. Window identity, navigation and one-shot state, Electron sessions and file writes remain the desktop host's responsibility.

Local link parity covers canonical base64url envelopes, field validation and synchronous current-proof checks. The Rust payload function requires plaintext already authenticated by the host with the profile-bound AEAD context. Profile keys, encryption, and OS protocol registration stay with the existing host. This slice leaves the application entry points on the Node implementation.

Run the paired contracts with `node scripts/check-rust-receipt-pdf.cjs` after `npm ci`, and the crate checks with `cargo test --locked --manifest-path rust/receipt-pdf/Cargo.toml`.
