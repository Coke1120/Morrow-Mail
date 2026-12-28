#![forbid(unsafe_code)]

const CRC_TABLES: [[u32; 256]; 16] = {
    let mut tables = [[0u32; 256]; 16];
    let mut index = 0;
    while index < 256 {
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
        tables[0][index] = crc;
        index += 1;
    }

    let mut slice = 1;
    while slice < 16 {
        let mut index = 0;
        while index < 256 {
            let prev = tables[slice - 1][index];
            tables[slice][index] = (prev >> 8) ^ tables[0][(prev & 0xff) as usize];
            index += 1;
        }
        slice += 1;
    }

    tables
};

/// Update an unfinalized IEEE 802.3 CRC-32 state using Slicing-by-16 lookup tables.
/// Kept out-of-line so the 16-table loop avoids spilling against caller I/O registers.
#[inline(never)]
pub fn update(mut crc: u32, bytes: &[u8]) -> u32 {
    let (chunks, remainder) = bytes.as_chunks::<16>();
    for chunk in chunks {
        let p1 = (CRC_TABLES[11][usize::from(chunk[4])] ^ CRC_TABLES[10][usize::from(chunk[5])])
            ^ (CRC_TABLES[9][usize::from(chunk[6])] ^ CRC_TABLES[8][usize::from(chunk[7])]);
        let p2 = (CRC_TABLES[7][usize::from(chunk[8])] ^ CRC_TABLES[6][usize::from(chunk[9])])
            ^ (CRC_TABLES[5][usize::from(chunk[10])] ^ CRC_TABLES[4][usize::from(chunk[11])]);
        let p3 = (CRC_TABLES[3][usize::from(chunk[12])] ^ CRC_TABLES[2][usize::from(chunk[13])])
            ^ (CRC_TABLES[1][usize::from(chunk[14])] ^ CRC_TABLES[0][usize::from(chunk[15])]);
        let w0 = crc ^ u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let p0 = (CRC_TABLES[15][(w0 & 0xff) as usize]
            ^ CRC_TABLES[14][((w0 >> 8) & 0xff) as usize])
            ^ (CRC_TABLES[13][((w0 >> 16) & 0xff) as usize]
                ^ CRC_TABLES[12][(w0 >> 24) as usize]);
        crc = (p1 ^ (p2 ^ p3)) ^ p0;
    }
    for &byte in remainder {
        crc = CRC_TABLES[0][((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_update(mut crc: u32, bytes: &[u8]) -> u32 {
        for &byte in bytes {
            crc = CRC_TABLES[0][((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
        }
        crc
    }

    fn synth_bytes(len: usize, seed: u32) -> Vec<u8> {
        let mut state = seed;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            out.push((state >> 24) as u8);
        }
        out
    }

    #[test]
    fn empty_and_rfc3720_check_value() {
        assert_eq!(!update(u32::MAX, b""), 0x0000_0000);
        assert_eq!(!update(u32::MAX, b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn matches_reference_for_all_lengths_1_to_63() {
        let data = synth_bytes(63, 0x1234_5678);
        for len in 1..=63 {
            let slice = &data[..len];
            assert_eq!(
                update(u32::MAX, slice),
                reference_update(u32::MAX, slice),
                "mismatch at len={len}"
            );
            assert_eq!(
                update(0xdead_beef, slice),
                reference_update(0xdead_beef, slice),
                "mismatch with custom seed at len={len}"
            );
        }
    }

    #[test]
    fn matches_reference_for_large_and_chunked_buffers() {
        let data = synth_bytes(131_077, 0x9e37_79b9);
        let expected = reference_update(u32::MAX, &data);
        assert_eq!(update(u32::MAX, &data), expected);

        for &chunk_size in &[1usize, 7, 15, 16, 17, 64 * 1024] {
            let mut crc = u32::MAX;
            for part in data.chunks(chunk_size) {
                crc = update(crc, part);
            }
            assert_eq!(crc, expected, "mismatch at chunk_size={chunk_size}");
        }
    }
}
