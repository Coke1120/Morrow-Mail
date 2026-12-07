#![forbid(unsafe_code)]

use std::io::{self, Read, Write};

const MAX_BYTES: usize = 256 * 1024;
const CR: u16 = 13;
const LF: u16 = 10;
const SPACE: u16 = 32;
const TAB: u16 = 9;

fn unfold(input: &[u16], output: &mut Vec<u8>) {
    let mut i = 0;
    while i < input.len() {
        let newline = i + usize::from(input[i] == CR);
        if input.get(newline) == Some(&LF) && matches!(input.get(newline + 1), Some(&SPACE | &TAB))
        {
            output.extend(SPACE.to_le_bytes());
            i = newline + 2;
            while matches!(input.get(i), Some(&SPACE | &TAB)) {
                i += 1;
            }
        } else {
            output.extend(input[i].to_le_bytes());
            i += 1;
        }
    }
}

fn main() -> io::Result<()> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES || bytes.len() % 2 != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let input: Vec<_> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    let mut output = Vec::with_capacity(4 + bytes.len());
    output.extend(b"EMD1");
    unfold(&input, &mut output);
    let mut stdout = io::stdout().lock();
    stdout.write_all(&output)?;
    stdout.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfolds_only_line_breaks_followed_by_horizontal_whitespace() {
        let original = "\r\n \tA\n\t B\r\r\n C\nD\r E\n\u{a0}F\r\n";
        let expected = " A B\r C\nD\r E\n\u{a0}F\r\n";
        let mut input: Vec<_> = original.encode_utf16().collect();
        input.extend([0xd800, SPACE, 0xdc00]);
        let mut output = Vec::new();
        unfold(&input, &mut output);
        let expected: Vec<_> = expected
            .encode_utf16()
            .chain([0xd800, SPACE, 0xdc00])
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(output, expected);
    }
}
