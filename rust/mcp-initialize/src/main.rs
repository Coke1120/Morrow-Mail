#![forbid(unsafe_code)]

use std::io::{self, Read, Write};

const MAX_INPUT: u64 = 64 * 1024;

fn main() -> io::Result<()> {
    let mut supported = std::env::args().skip(1);
    let latest = supported
        .next()
        .ok_or_else(|| io::Error::other("missing supported protocols"))?;
    if latest == "--ping" && supported.len() == 0 {
        return io::stdout().write_all(b"{}");
    }
    let mut requested = String::new();
    io::stdin()
        .take(MAX_INPUT + 1)
        .read_to_string(&mut requested)?;
    if requested.len() as u64 > MAX_INPUT {
        return Err(io::Error::other("protocol request exceeds input limit"));
    }
    let selected = if requested == latest || supported.any(|version| version == requested) {
        &requested
    } else {
        &latest
    };
    io::stdout().write_all(selected.as_bytes())
}
