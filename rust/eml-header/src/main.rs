#![forbid(unsafe_code)]

use std::io::{self, Read, Write};

const HEADER_LIMIT: usize = 256 * 1024;
const KNOWN_FIELDS: [&[u8]; 5] = [b"from", b"date", b"subject", b"message-id", b"to"];

fn recognize(bytes: &[u8], complete: bool) -> bool {
    let separator = bytes.iter().enumerate().find_map(|(index, byte)| {
        if *byte != b'\n' {
            return None;
        }
        let next = &bytes[index + 1..];
        (next.starts_with(b"\n") || next.starts_with(b"\r\n"))
            .then(|| index - usize::from(bytes[..index].ends_with(b"\r")))
    });
    let end = match separator {
        Some(end) => end,
        None if complete && bytes.ends_with(b"\r\n") => bytes.len() - 2,
        None => return false,
    };

    let mut lines = bytes[..end].split(|byte| *byte == b'\n').peekable();
    let mut seen_field = false;
    let mut known_field = false;
    while let Some(mut line) = lines.next() {
        if lines.peek().is_some() {
            line = line.strip_suffix(b"\r").unwrap_or(line);
        }
        if line.iter().any(|byte| matches!(byte, 0 | b'\r')) {
            return false;
        }
        if seen_field && matches!(line.first(), Some(b' ' | b'\t')) {
            continue;
        }
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            return false;
        };
        let name = &line[..colon];
        if name.is_empty() || !name.iter().all(|byte| (b'!'..=b'~').contains(byte)) {
            return false;
        }
        seen_field = true;
        known_field |= KNOWN_FIELDS
            .iter()
            .any(|field| name.eq_ignore_ascii_case(field));
    }
    known_field
}

fn main() -> io::Result<()> {
    let complete = match std::env::args().nth(1).as_deref() {
        Some("complete") => true,
        Some("truncated") => false,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid EML input mode",
            ))
        }
    };
    let mut bytes = Vec::new();
    io::stdin()
        .take((HEADER_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > HEADER_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "EML preview exceeds header limit",
        ));
    }
    writeln!(
        io::stdout(),
        "EML1:{}",
        u8::from(recognize(&bytes, complete))
    )
}

#[cfg(test)]
mod tests {
    use super::recognize;

    #[test]
    fn recognizes_existing_header_framing() {
        assert!(recognize(
            b"X-Custom: value\r\nfRoM: sender\n\tcontinued\r\n\n\x00body",
            false
        ));
        assert!(recognize(b"Subject: header-only\r\n", true));
        assert!(!recognize(b"Subject: header-only\r\n", false));
        assert!(!recognize(b"Subject: unfinished\n", true));
        assert!(!recognize(b"X-Only: unknown\r\n\r\n", true));
        assert!(!recognize(b"From: sender\r\n folding\x00\r\n\r\n", true));
        assert!(!recognize(b" From: sender\r\n\r\n", true));
        assert!(!recognize(b"From: sender\r\r\n\r\n", true));
    }
}
