use crate::dev_profile::open_profile_file;
use std::{
    io::{self, ErrorKind, Read},
    path::Path,
};

const DATABASE: &str = "templates.sqlite";
const MAX_DATABASE_BYTES: u64 = 8 * 1024 * 1024;

pub fn read(profile: &Path, account: Option<&str>) -> io::Result<Option<Vec<u8>>> {
    let file = match open_profile_file(profile, DATABASE) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    for sidecar in [
        "templates.sqlite-journal",
        "templates.sqlite-wal",
        "templates.sqlite-shm",
    ] {
        match open_profile_file(profile, sidecar) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "Templates snapshot has a sidecar",
                ))
            }
        }
    }
    // shortcut: small stationary development snapshots only, use asynchronous reads for live stores.
    let mut input = serde_json::to_vec(&account)?;
    input.push(b'\n');
    let header_len = input.len();
    file.take(MAX_DATABASE_BYTES + 1).read_to_end(&mut input)?;
    if (input.len() - header_len) as u64 > MAX_DATABASE_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Templates snapshot is too large",
        ));
    }
    Ok(Some(input))
}
