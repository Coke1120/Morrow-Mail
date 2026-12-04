#![forbid(unsafe_code)]

#[path = "../../desktop-fixture/zip_directory.rs"]
mod zip_directory;

use std::io::{self, Read};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut raw = Vec::new();
    io::stdin()
        .lock()
        .take(u64::from(zip_directory::MAX_BYTES) + 1)
        .read_to_end(&mut raw)?;
    let reply =
        zip_directory::read(&raw).unwrap_or_else(|error| serde_json::json!({ "error": error }));
    serde_json::to_writer(io::stdout().lock(), &reply)?;
    Ok(())
}
