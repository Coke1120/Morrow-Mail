#![forbid(unsafe_code)]

//! Byte-level line scanning for the Electron host's bounded MBOX reader.

use std::io::{self, Read, Write};

const MAX_CHUNK: usize = 64 * 1024;

fn read_first_byte(input: &mut impl Read) -> io::Result<Option<u8>> {
    let mut byte = [0; 1];
    loop {
        match input.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn flush_output(output: &mut impl Write) -> io::Result<()> {
    loop {
        match output.flush() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Each request is a little-endian u32 length followed by raw bytes.
/// Each reply starts with MBX1 and has one bit per byte, set for LF, least-significant bit first.
fn scan(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut bytes = vec![0; MAX_CHUNK];
    let mut bitmap = vec![0; MAX_CHUNK / 8];
    loop {
        let mut length = [0; 4];
        let Some(first) = read_first_byte(&mut input)? else {
            return Ok(());
        };
        length[0] = first;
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
        flush_output(&mut output)?;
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

    struct InterruptedReader<'a> {
        data: &'a [u8],
        pos: usize,
        interrupt_on_calls: &'a [usize],
        calls: usize,
    }

    impl<'a> InterruptedReader<'a> {
        fn new(data: &'a [u8], interrupt_on_calls: &'a [usize]) -> Self {
            Self {
                data,
                pos: 0,
                interrupt_on_calls,
                calls: 0,
            }
        }
    }

    impl Read for InterruptedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let call = self.calls;
            self.calls += 1;
            if self.interrupt_on_calls.contains(&call) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "injected EINTR"));
            }
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    struct InterruptedWriter {
        inner: Vec<u8>,
        interrupt_first_flush: bool,
    }

    impl Write for InterruptedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.interrupt_first_flush {
                self.interrupt_first_flush = false;
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "injected flush EINTR",
                ));
            }
            Ok(())
        }
    }

    #[test]
    fn retries_interrupted_reads_at_frame_start_mid_frame_and_eof() {
        let mut requests = Vec::new();
        for chunk in [&b"\xff\n\r\nxxx\n\n"[..], &b"no LF"[..]] {
            requests.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            requests.extend_from_slice(chunk);
        }

        // Inject EINTR twice before frame 1 first byte (calls 0, 1), during frame 1 header/body
        // (calls 3, 5), before frame 2 first byte (call 7), and immediately before EOF (call 11).
        let mut reader = InterruptedReader::new(&requests, &[0, 1, 3, 5, 7, 11]);
        let mut writer = InterruptedWriter {
            inner: Vec::new(),
            interrupt_first_flush: true,
        };
        scan(&mut reader, &mut writer).unwrap();
        assert_eq!(writer.inner, b"MBX1\x8a\x01MBX1\x00");
        assert_eq!(reader.calls, 13);
        assert!(!writer.interrupt_first_flush);

        // Also verify EINTR before immediate EOF on an empty stream exits cleanly.
        let mut empty_reader = InterruptedReader::new(&[], &[0, 1]);
        let mut empty_reply = Vec::new();
        scan(&mut empty_reader, &mut empty_reply).unwrap();
        assert!(empty_reply.is_empty());
        assert_eq!(empty_reader.calls, 3);
    }

    #[test]
    fn propagates_non_interrupted_error_on_first_byte() {
        struct FailingReader;
        impl Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
            }
        }

        let mut reply = Vec::new();
        let err = scan(FailingReader, &mut reply).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(reply.is_empty());
    }

    #[test]
    fn preserves_mbox_boundary_sizes_and_zero_length_rejection() {
        // Zero-length frame must be rejected with InvalidData and no output.
        let mut zero_reply = Vec::new();
        let err = scan(&0u32.to_le_bytes()[..], &mut zero_reply).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(zero_reply.is_empty());

        // 1-byte and MAX_CHUNK (64 KiB) boundary frames.
        let mut max_chunk = vec![b'x'; MAX_CHUNK];
        max_chunk[0] = b'\n';
        max_chunk[7] = b'\n';
        max_chunk[8] = b'\n';
        max_chunk[MAX_CHUNK - 1] = b'\n';

        let mut requests = Vec::new();
        for chunk in [&b"\n"[..], &b"a"[..], &max_chunk[..]] {
            requests.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            requests.extend_from_slice(chunk);
        }

        let mut replies = Vec::new();
        scan(&requests[..], &mut replies).unwrap();

        let mut expected = Vec::new();
        expected.extend_from_slice(b"MBX1\x01");
        expected.extend_from_slice(b"MBX1\x00");
        expected.extend_from_slice(b"MBX1");
        let mut expected_max_bits = vec![0u8; MAX_CHUNK / 8];
        expected_max_bits[0] = 0b1000_0001;
        expected_max_bits[1] = 0b0000_0001;
        expected_max_bits[(MAX_CHUNK / 8) - 1] = 0b1000_0000;
        expected.extend_from_slice(&expected_max_bits);

        assert_eq!(replies, expected);
    }
}
