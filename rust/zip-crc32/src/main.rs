//! Checksums for one bounded ZIP job, using little-endian integers over stdio.
#![forbid(unsafe_code)]

use std::io::{self, Read, Write};

const MAX_FILES: u32 = 65_535;
const MAX_FILE_BYTES: u32 = 64 * 1024 * 1024;
const MAX_ZIP_BYTES: u32 = 128 * 1024 * 1024;

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                0xedb88320 ^ (crc >> 1)
            };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
};

fn read_u32(input: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn checksums(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let count = read_u32(&mut input)?;
    if count > MAX_FILES {
        return Err(invalid());
    }
    let mut output_bytes = Vec::with_capacity(count as usize * 4);
    let mut buffer = [0; 32 * 1024];
    let mut budget = MAX_ZIP_BYTES;
    for _ in 0..count {
        let size = read_u32(&mut input)?;
        if size > MAX_FILE_BYTES || size > budget {
            return Err(invalid());
        }
        budget -= size;
        let mut remaining = size as usize;
        let mut crc = u32::MAX;
        while remaining > 0 {
            let length = remaining.min(buffer.len());
            input.read_exact(&mut buffer[..length])?;
            for &byte in &buffer[..length] {
                crc = CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
            }
            remaining -= length;
        }
        output_bytes.extend_from_slice(&(!crc).to_le_bytes());
    }
    if input.read(&mut buffer[..1])? != 0 {
        return Err(invalid());
    }
    output.write_all(&output_bytes)?;
    output.flush()
}

fn main() -> io::Result<()> {
    checksums(io::stdin().lock(), io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_canonical_crc_and_empty_file() {
        let mut output = Vec::new();
        checksums(&b"\x02\0\0\0\x09\0\0\x00123456789\0\0\0\0"[..], &mut output).unwrap();
        assert_eq!(output, [0x26, 0x39, 0xf4, 0xcb, 0, 0, 0, 0]);
    }

    #[test]
    fn fails_without_returning_partial_results() {
        for input in [
            &b"\x02\0\0\0\0\0\0\0"[..],
            &b"\x01\0\0\0\0\0\0\x05"[..],
            &b"\x00\x00\x01\x00"[..],
            &b"\0\0\0\0extra"[..],
        ] {
            let mut output = Vec::new();
            assert!(checksums(input, &mut output).is_err());
            assert!(output.is_empty());
        }
    }
}
