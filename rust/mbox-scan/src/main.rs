#![forbid(unsafe_code)]

//! Byte-level line scanning for the Electron host's bounded MBOX reader.

use std::io::{self, Read, Write};

const MAX_CHUNK: usize = 256 * 1024;

/// Each request is a little-endian u32 length followed by raw bytes.
/// Each reply starts with MBX1 and has one bit per byte, set for LF, least-significant bit first.
fn scan(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut bytes = vec![0; MAX_CHUNK];
    let mut bitmap = vec![0; MAX_CHUNK / 8];
    loop {
        let mut length = [0; 4];
        if input.read(&mut length[..1])? == 0 {
            return Ok(());
        }
        input.read_exact(&mut length[1..])?;
        let size = u32::from_le_bytes(length) as usize;
        if size == 0 || size > MAX_CHUNK {
            return Err(io::ErrorKind::InvalidData.into());
        }
        input.read_exact(&mut bytes[..size])?;
        let bits = &mut bitmap[..size.div_ceil(8)];
        bits.fill(0);
        for (index, byte) in bytes[..size].iter().enumerate() {
            if *byte == b'\n' {
                bits[index / 8] |= 1 << (index % 8);
            }
        }
        output.write_all(b"MBX1")?;
        output.write_all(bits)?;
        output.flush()?;
    }
}

fn main() -> io::Result<()> {
    scan(io::stdin().lock(), io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_binary_chunks_and_resets_the_bitmap() {
        let mut requests = Vec::new();
        for chunk in [&b"\xff\n\r\nxxx\n\n"[..], &b"no LF"[..]] {
            requests.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            requests.extend_from_slice(chunk);
        }
        let mut replies = Vec::new();
        scan(&requests[..], &mut replies).unwrap();
        assert_eq!(replies, b"MBX1\x8a\x01MBX1\x00");
    }

    #[test]
    fn rejects_oversize_and_truncated_requests() {
        for request in [
            &((MAX_CHUNK as u32 + 1).to_le_bytes())[..],
            &[2, 0, 0, 0, b'\n'],
            &[2, 0],
        ] {
            let mut reply = Vec::new();
            assert!(scan(request, &mut reply).is_err());
            assert!(reply.is_empty());
        }
    }
}
