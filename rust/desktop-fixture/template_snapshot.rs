use crate::dev_profile::read_sqlite_snapshot;
use std::{io, path::Path};

pub fn read(profile: &Path, account: Option<&str>) -> io::Result<Option<Vec<u8>>> {
    let Some(snapshot) = read_sqlite_snapshot(profile, "templates.sqlite")? else {
        return Ok(None);
    };
    let mut input = serde_json::to_vec(&account)?;
    input.push(b'\n');
    input.extend(snapshot);
    Ok(Some(input))
}
