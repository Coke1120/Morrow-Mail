#![forbid(unsafe_code)]

use std::io::{self, Write};

const CATALOG: &str = include_str!("../../../shared/imap-smtp-preset-cards.json");

fn main() -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(CATALOG.as_bytes())?;
    stdout.flush()
}
