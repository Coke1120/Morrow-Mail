#![forbid(unsafe_code)]

use std::io::{self, Read};

const MAX_BYTES: usize = 256 * 1024;
const MAX_ROWS: usize = 500;
type Date = (String, bool);

fn has_offset(value: &str) -> bool {
    match value.as_bytes() {
        [.., b'+' | b'-', a, b, c, d] | [.., b'+' | b'-', a, b, b':', c, d] => {
            [a, b, c, d].into_iter().all(u8::is_ascii_digit)
        }
        _ => false,
    }
}

fn project((value, utc): Date, all_day: bool) -> String {
    if all_day {
        return value[..value.len().min(10)].to_owned();
    }
    if value.is_empty() || value.ends_with(['Z', 'z']) || has_offset(&value) || !utc {
        return value;
    }
    let stem = value.trim_end_matches('0');
    let value = if stem.len() < value.len() {
        stem.strip_suffix('.').unwrap_or(&value)
    } else {
        &value
    };
    format!("{value}Z")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = Vec::new();
    io::stdin()
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut input)?;
    if input.len() > MAX_BYTES {
        return Err("calendar date request is too large".into());
    }
    let rows: Vec<(Date, Date, bool)> = serde_json::from_slice(&input)?;
    if rows.len() > MAX_ROWS
        || rows
            .iter()
            .any(|(start, end, _)| !start.0.is_ascii() || !end.0.is_ascii())
    {
        return Err("unsupported calendar dates".into());
    }
    let dates: Vec<_> = rows
        .into_iter()
        .map(|(start, end, all_day)| [project(start, all_day), project(end, all_day)])
        .collect();
    serde_json::to_writer(io::stdout().lock(), &("calendar-dates-v1", dates))?;
    Ok(())
}
