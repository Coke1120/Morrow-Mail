//! Frames one bounded mboxrd body using raw bytes over stdio.
#![forbid(unsafe_code)]

use std::io::{self, BufWriter, Read, Write};

const MAX_BYTES: usize = 32 * 1024 * 1024;

fn frame(input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut body = Vec::new();
    input.take((MAX_BYTES + 1) as u64).read_to_end(&mut body)?;
    if body.len() > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }

    output.write_all(b"MFR1")?;
    for line in body.split_inclusive(|&byte| byte == b'\n') {
        let quotes = line.iter().take_while(|&&byte| byte == b'>').count();
        if line[quotes..].starts_with(b"From ") {
            output.write_all(b">")?;
        }
        output.write_all(line)?;
    }
    output.flush()
}

fn main() -> io::Result<()> {
    frame(io::stdin().lock(), BufWriter::new(io::stdout().lock()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_only_physical_from_lines() {
        let mut output = Vec::new();
        frame(
            &b"From start\r\n>>From quoted\n\n\xff\0\rFrom after CR\nFrom\tno\n From no\nFrom end"
                [..],
            &mut output,
        )
        .unwrap();
        assert_eq!(
            output,
            b"MFR1>From start\r\n>>>From quoted\n\n\xff\0\rFrom after CR\nFrom\tno\n From no\n>From end"
        );
    }

    #[test]
    fn rejects_oversize_input_without_a_response() {
        let mut output = Vec::new();
        assert!(frame(io::repeat(0).take((MAX_BYTES + 1) as u64), &mut output).is_err());
        assert!(output.is_empty());
    }
}
