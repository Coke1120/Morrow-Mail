#![forbid(unsafe_code)]

use crate::{Error, Result};
use std::io::{Read, Write};
use std::sync::LazyLock;

pub const MAX_DEFLATE_OUTPUT: u64 = 512 * 1024 * 1024;
const WINDOW_SIZE: usize = 32_768;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const MAX_BITS: usize = 15;
const ROOT_BITS: u8 = 9;
const ROOT_SIZE: usize = 1 << ROOT_BITS;
const IO_BUF_SIZE: usize = 8192;

const INVALID_DEFLATE: Error = Error::new("Invalid signed update archive.");

const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

#[derive(Clone, Copy)]
enum TableKind {
    CodeLength,
    LitLen,
    Distance,
}

struct HuffmanTable {
    root: [u32; ROOT_SIZE],
    counts: [u16; MAX_BITS + 1],
    first_code: [u32; MAX_BITS + 1],
    first_sym: [u16; MAX_BITS + 1],
    symbols: [u16; 288],
    max_len: u8,
}

impl HuffmanTable {
    fn build(lengths: &[u8], kind: TableKind) -> Result<Self> {
        if lengths.len() > 288 {
            return Err(INVALID_DEFLATE);
        }
        let max_allowed_bits = match kind {
            TableKind::CodeLength => 7,
            TableKind::LitLen | TableKind::Distance => MAX_BITS,
        };

        let mut counts = [0u16; MAX_BITS + 1];
        let mut max_len = 0u8;
        let mut non_zero = 0u16;

        for &len in lengths {
            if usize::from(len) > max_allowed_bits {
                return Err(INVALID_DEFLATE);
            }
            if len > 0 {
                counts[usize::from(len)] += 1;
                non_zero += 1;
                if len > max_len {
                    max_len = len;
                }
            }
        }

        if non_zero == 0 {
            if matches!(kind, TableKind::Distance) {
                return Ok(Self {
                    root: [0; ROOT_SIZE],
                    counts,
                    first_code: [0; MAX_BITS + 1],
                    first_sym: [0; MAX_BITS + 1],
                    symbols: [0; 288],
                    max_len: 0,
                });
            }
            return Err(INVALID_DEFLATE);
        }

        let mut left: i32 = 1;
        for &count in &counts[1..=max_allowed_bits] {
            left = (left << 1) - i32::from(count);
            if left < 0 {
                return Err(INVALID_DEFLATE);
            }
        }
        if left > 0 {
            let single_one_bit = non_zero == 1 && max_len == 1;
            match kind {
                TableKind::CodeLength => return Err(INVALID_DEFLATE),
                TableKind::LitLen | TableKind::Distance if !single_one_bit => {
                    return Err(INVALID_DEFLATE)
                }
                TableKind::LitLen | TableKind::Distance => {}
            }
        }

        let mut next_code = [0u32; MAX_BITS + 1];
        let mut first_code = [0u32; MAX_BITS + 1];
        let mut first_sym = [0u16; MAX_BITS + 1];
        let mut code = 0u32;
        let mut sym_offset = 0u16;
        for bits in 1..=MAX_BITS {
            code = (code + u32::from(counts[bits - 1])) << 1;
            next_code[bits] = code;
            first_code[bits] = code;
            first_sym[bits] = sym_offset;
            sym_offset += counts[bits];
        }

        let mut write_offs = first_sym;
        let mut symbols = [0u16; 288];
        let mut root = [0u32; ROOT_SIZE];

        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let len_idx = usize::from(len);
            let c = next_code[len_idx];
            next_code[len_idx] += 1;

            let slot = usize::from(write_offs[len_idx]);
            write_offs[len_idx] += 1;
            symbols[slot] = sym as u16;

            if len <= ROOT_BITS {
                let mut rev = 0usize;
                for bit in 0..len {
                    if (c >> (len - 1 - bit)) & 1 != 0 {
                        rev |= 1 << bit;
                    }
                }
                let step = 1usize << len;
                let entry = (u32::from(len) << 16) | (sym as u32);
                let mut idx = rev;
                while idx < ROOT_SIZE {
                    root[idx] = entry;
                    idx += step;
                }
            }
        }

        Ok(Self {
            root,
            counts,
            first_code,
            first_sym,
            symbols,
            max_len,
        })
    }

    fn decode<R: Read>(&self, bits: &mut BitReader<R>) -> Result<u16> {
        if self.max_len == 0 {
            return Err(INVALID_DEFLATE);
        }
        let avail = bits.ensure_at_least_up_to_9()?;
        if avail == 0 {
            return Err(INVALID_DEFLATE);
        }
        let entry = self.root[(bits.bit_buf & ((ROOT_SIZE as u64) - 1)) as usize];
        if entry != 0 {
            let len = (entry >> 16) as u8;
            if len <= avail {
                bits.drop_bits(len);
                return Ok((entry & 0xffff) as u16);
            }
            return Err(INVALID_DEFLATE);
        }

        let mut code = 0u32;
        for len in 1..=usize::from(self.max_len) {
            let bit = bits.read_bits(1)?;
            code = (code << 1) | bit;
            let count = u32::from(self.counts[len]);
            if count > 0 {
                let base = self.first_code[len];
                if code >= base && (code - base) < count {
                    let idx = usize::from(self.first_sym[len]) + (code - base) as usize;
                    return Ok(self.symbols[idx]);
                }
            }
        }
        Err(INVALID_DEFLATE)
    }
}

static FIXED_TABLES: LazyLock<(HuffmanTable, HuffmanTable)> = LazyLock::new(|| {
    let mut lit_lengths = [0u8; 288];
    lit_lengths[..=143].fill(8);
    lit_lengths[144..=255].fill(9);
    lit_lengths[256..=279].fill(7);
    lit_lengths[280..=287].fill(8);
    let dist_lengths = [5u8; 32];
    let lit = HuffmanTable::build(&lit_lengths, TableKind::LitLen).expect("valid fixed lit table");
    let dist =
        HuffmanTable::build(&dist_lengths, TableKind::Distance).expect("valid fixed dist table");
    (lit, dist)
});

struct BitReader<R: Read> {
    reader: R,
    compressed_remaining: u64,
    buf: [u8; IO_BUF_SIZE],
    buf_pos: usize,
    buf_len: usize,
    bit_buf: u64,
    bit_count: u8,
}

impl<R: Read> BitReader<R> {
    fn new(reader: R, compressed_len: u64) -> Self {
        Self {
            reader,
            compressed_remaining: compressed_len,
            buf: [0u8; IO_BUF_SIZE],
            buf_pos: 0,
            buf_len: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn refill_byte(&mut self) -> Result<bool> {
        if self.buf_pos == self.buf_len {
            if self.compressed_remaining == 0 {
                return Ok(false);
            }
            let want = (self.compressed_remaining as usize).min(self.buf.len());
            let n = self
                .reader
                .read(&mut self.buf[..want])
                .map_err(|_| INVALID_DEFLATE)?;
            if n == 0 {
                return Err(INVALID_DEFLATE);
            }
            self.buf_pos = 0;
            self.buf_len = n;
            self.compressed_remaining -= n as u64;
        }
        let byte = self.buf[self.buf_pos];
        self.buf_pos += 1;
        self.bit_buf |= u64::from(byte) << self.bit_count;
        self.bit_count += 8;
        Ok(true)
    }

    fn ensure_at_least_up_to_9(&mut self) -> Result<u8> {
        while self.bit_count < ROOT_BITS {
            if !self.refill_byte()? {
                break;
            }
        }
        Ok(self.bit_count)
    }

    fn drop_bits(&mut self, n: u8) {
        self.bit_buf >>= n;
        self.bit_count -= n;
    }

    fn read_bits(&mut self, n: u8) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        while self.bit_count < n {
            if !self.refill_byte()? {
                return Err(INVALID_DEFLATE);
            }
        }
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.drop_bits(n);
        Ok(val)
    }

    fn align_to_byte(&mut self) {
        let discard = self.bit_count % 8;
        if discard != 0 {
            self.drop_bits(discard);
        }
    }

    fn read_aligned_u16_le(&mut self) -> Result<u16> {
        let mut bytes = [0u8; 2];
        self.read_aligned_exact(&mut bytes)?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn read_aligned_exact(&mut self, mut dest: &mut [u8]) -> Result<()> {
        while !dest.is_empty() && self.bit_count >= 8 {
            dest[0] = (self.bit_buf & 0xff) as u8;
            self.drop_bits(8);
            dest = &mut dest[1..];
        }
        while !dest.is_empty() && self.buf_pos < self.buf_len {
            let take = dest.len().min(self.buf_len - self.buf_pos);
            dest[..take].copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + take]);
            self.buf_pos += take;
            dest = &mut dest[take..];
        }
        while !dest.is_empty() {
            if self.compressed_remaining == 0 {
                return Err(INVALID_DEFLATE);
            }
            let want = (self.compressed_remaining as usize).min(dest.len());
            let n = self
                .reader
                .read(&mut dest[..want])
                .map_err(|_| INVALID_DEFLATE)?;
            if n == 0 {
                return Err(INVALID_DEFLATE);
            }
            self.compressed_remaining -= n as u64;
            dest = &mut dest[n..];
        }
        Ok(())
    }

    fn finish_exact(&self) -> Result<()> {
        if self.compressed_remaining != 0 || self.buf_pos != self.buf_len || self.bit_count >= 8 {
            return Err(INVALID_DEFLATE);
        }
        Ok(())
    }
}

struct InflateSink<'a, W: Write> {
    window: Vec<u8>,
    win_pos: usize,
    out_buf: [u8; IO_BUF_SIZE],
    out_pos: usize,
    total_written: u64,
    expected_len: u64,
    writer: &'a mut W,
}

impl<'a, W: Write> InflateSink<'a, W> {
    fn new(expected_len: u64, writer: &'a mut W) -> Self {
        Self {
            window: vec![0u8; WINDOW_SIZE],
            win_pos: 0,
            out_buf: [0u8; IO_BUF_SIZE],
            out_pos: 0,
            total_written: 0,
            expected_len,
            writer,
        }
    }

    fn flush_out(&mut self) -> Result<()> {
        if self.out_pos > 0 {
            self.writer
                .write_all(&self.out_buf[..self.out_pos])
                .map_err(|_| INVALID_DEFLATE)?;
            self.out_pos = 0;
        }
        Ok(())
    }

    fn push_byte(&mut self, byte: u8) -> Result<()> {
        if self.total_written >= self.expected_len {
            return Err(INVALID_DEFLATE);
        }
        self.window[self.win_pos] = byte;
        self.win_pos = (self.win_pos + 1) & WINDOW_MASK;
        self.out_buf[self.out_pos] = byte;
        self.out_pos += 1;
        self.total_written += 1;
        if self.out_pos == self.out_buf.len() {
            self.flush_out()?;
        }
        Ok(())
    }

    fn push_slice(&mut self, slice: &[u8]) -> Result<()> {
        let next_total = self
            .total_written
            .checked_add(slice.len() as u64)
            .ok_or(INVALID_DEFLATE)?;
        if next_total > self.expected_len {
            return Err(INVALID_DEFLATE);
        }
        for &byte in slice {
            self.window[self.win_pos] = byte;
            self.win_pos = (self.win_pos + 1) & WINDOW_MASK;
            self.out_buf[self.out_pos] = byte;
            self.out_pos += 1;
            if self.out_pos == self.out_buf.len() {
                self.flush_out()?;
            }
        }
        self.total_written = next_total;
        Ok(())
    }

    fn copy_match(&mut self, distance: usize, length: usize) -> Result<()> {
        if distance == 0
            || distance > WINDOW_SIZE
            || (distance as u64) > self.total_written
            || self
                .total_written
                .checked_add(length as u64)
                .is_none_or(|t| t > self.expected_len)
        {
            return Err(INVALID_DEFLATE);
        }
        for _ in 0..length {
            let src = self.win_pos.wrapping_sub(distance) & WINDOW_MASK;
            let byte = self.window[src];
            self.window[self.win_pos] = byte;
            self.win_pos = (self.win_pos + 1) & WINDOW_MASK;
            self.out_buf[self.out_pos] = byte;
            self.out_pos += 1;
            self.total_written += 1;
            if self.out_pos == self.out_buf.len() {
                self.flush_out()?;
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<u64> {
        self.flush_out()?;
        self.writer.flush().map_err(|_| INVALID_DEFLATE)?;
        if self.total_written != self.expected_len {
            return Err(INVALID_DEFLATE);
        }
        Ok(self.total_written)
    }
}

fn decode_huffman_block<R: Read, W: Write>(
    bits: &mut BitReader<R>,
    lit_table: &HuffmanTable,
    dist_table: &HuffmanTable,
    sink: &mut InflateSink<'_, W>,
) -> Result<()> {
    loop {
        let sym = lit_table.decode(bits)?;
        if sym < 256 {
            sink.push_byte(sym as u8)?;
        } else if sym == 256 {
            return Ok(());
        } else {
            let len_idx = usize::from(sym) - 257;
            if len_idx >= LEN_BASE.len() {
                return Err(INVALID_DEFLATE);
            }
            let extra_len = bits.read_bits(LEN_EXTRA[len_idx])? as usize;
            let length = usize::from(LEN_BASE[len_idx]) + extra_len;

            let dist_sym = usize::from(dist_table.decode(bits)?);
            if dist_sym >= DIST_BASE.len() {
                return Err(INVALID_DEFLATE);
            }
            let extra_dist = bits.read_bits(DIST_EXTRA[dist_sym])? as usize;
            let distance = usize::from(DIST_BASE[dist_sym]) + extra_dist;

            sink.copy_match(distance, length)?;
        }
    }
}

fn decode_dynamic_tables<R: Read>(bits: &mut BitReader<R>) -> Result<(HuffmanTable, HuffmanTable)> {
    let hlit = bits.read_bits(5)? as usize + 257;
    let hdist = bits.read_bits(5)? as usize + 1;
    let hclen = bits.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 32 || hclen > 19 {
        return Err(INVALID_DEFLATE);
    }

    let mut cl_lengths = [0u8; 19];
    for i in 0..hclen {
        cl_lengths[CL_ORDER[i]] = bits.read_bits(3)? as u8;
    }
    let cl_table = HuffmanTable::build(&cl_lengths, TableKind::CodeLength)?;

    let total = hlit + hdist;
    let mut lengths = [0u8; 286 + 32];
    let mut i = 0usize;
    while i < total {
        let sym = cl_table.decode(bits)?;
        match sym {
            0..=15 => {
                lengths[i] = sym as u8;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err(INVALID_DEFLATE);
                }
                let repeat = 3 + bits.read_bits(2)? as usize;
                if i + repeat > total {
                    return Err(INVALID_DEFLATE);
                }
                let prev = lengths[i - 1];
                lengths[i..i + repeat].fill(prev);
                i += repeat;
            }
            17 => {
                let repeat = 3 + bits.read_bits(3)? as usize;
                if i + repeat > total {
                    return Err(INVALID_DEFLATE);
                }
                lengths[i..i + repeat].fill(0);
                i += repeat;
            }
            18 => {
                let repeat = 11 + bits.read_bits(7)? as usize;
                if i + repeat > total {
                    return Err(INVALID_DEFLATE);
                }
                lengths[i..i + repeat].fill(0);
                i += repeat;
            }
            _ => return Err(INVALID_DEFLATE),
        }
    }

    if lengths[256] == 0 {
        return Err(INVALID_DEFLATE);
    }

    let lit_table = HuffmanTable::build(&lengths[..hlit], TableKind::LitLen)?;
    let dist_table = HuffmanTable::build(&lengths[hlit..total], TableKind::Distance)?;
    Ok((lit_table, dist_table))
}

/// Stream-decode a bounded RFC 1951 raw DEFLATE payload into `writer`,
/// enforcing `expected_uncompressed_len <= MAX_DEFLATE_OUTPUT` and exact
/// consumption of `compressed_len` with zero trailing garbage bytes.
pub fn inflate_raw_bounded_to_writer<R: Read, W: Write>(
    reader: R,
    compressed_len: u64,
    expected_uncompressed_len: u64,
    writer: &mut W,
) -> Result<u64> {
    if expected_uncompressed_len > MAX_DEFLATE_OUTPUT {
        return Err(INVALID_DEFLATE);
    }

    let mut bits = BitReader::new(reader, compressed_len);
    let mut sink = InflateSink::new(expected_uncompressed_len, writer);
    let mut stored_buf = [0u8; IO_BUF_SIZE];

    loop {
        let bfinal = bits.read_bits(1)?;
        let btype = bits.read_bits(2)?;
        match btype {
            0 => {
                bits.align_to_byte();
                let len = bits.read_aligned_u16_le()?;
                let nlen = bits.read_aligned_u16_le()?;
                if len ^ nlen != 0xffff {
                    return Err(INVALID_DEFLATE);
                }
                let mut remaining = usize::from(len);
                if sink
                    .total_written
                    .checked_add(remaining as u64)
                    .is_none_or(|t| t > expected_uncompressed_len)
                {
                    return Err(INVALID_DEFLATE);
                }
                while remaining > 0 {
                    let chunk = remaining.min(stored_buf.len());
                    bits.read_aligned_exact(&mut stored_buf[..chunk])?;
                    sink.push_slice(&stored_buf[..chunk])?;
                    remaining -= chunk;
                }
            }
            1 => {
                let (lit_table, dist_table) = &*FIXED_TABLES;
                decode_huffman_block(&mut bits, lit_table, dist_table, &mut sink)?;
            }
            2 => {
                let (lit_table, dist_table) = decode_dynamic_tables(&mut bits)?;
                decode_huffman_block(&mut bits, &lit_table, &dist_table, &mut sink)?;
            }
            _ => return Err(INVALID_DEFLATE),
        }
        if bfinal == 1 {
            break;
        }
    }

    bits.finish_exact()?;
    sink.finish()
}

/// Decode a bounded RFC 1951 raw DEFLATE stream into a `Vec<u8>`.
pub fn inflate_raw_bounded<R: Read>(
    reader: R,
    compressed_len: u64,
    expected_uncompressed_len: u64,
) -> Result<Vec<u8>> {
    if expected_uncompressed_len > MAX_DEFLATE_OUTPUT {
        return Err(INVALID_DEFLATE);
    }
    let cap = usize::try_from(expected_uncompressed_len.min(64 * 1024)).unwrap_or(0);
    let mut out = Vec::with_capacity(cap);
    inflate_raw_bounded_to_writer(reader, compressed_len, expected_uncompressed_len, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn write_bits_lsb(out: &mut Vec<u8>, bit_buf: &mut u64, bit_cnt: &mut u8, val: u32, n: u8) {
        *bit_buf |= u64::from(val) << *bit_cnt;
        *bit_cnt += n;
        while *bit_cnt >= 8 {
            out.push((*bit_buf & 0xff) as u8);
            *bit_buf >>= 8;
            *bit_cnt -= 8;
        }
    }

    fn write_msb_code(out: &mut Vec<u8>, bit_buf: &mut u64, bit_cnt: &mut u8, code: u32, len: u8) {
        for i in (0..len).rev() {
            write_bits_lsb(out, bit_buf, bit_cnt, (code >> i) & 1, 1);
        }
    }

    fn flush_bits(out: &mut Vec<u8>, bit_buf: &mut u64, bit_cnt: &mut u8) {
        if *bit_cnt > 0 {
            out.push((*bit_buf & 0xff) as u8);
            *bit_buf = 0;
            *bit_cnt = 0;
        }
    }

    #[test]
    fn decodes_stored_fixed_dynamic_and_rejects_trailing_or_overflow() {
        // Block 1 (Stored): "Hello"
        // Block 2 (Fixed Huffman): ", "
        // Block 3 (Dynamic Huffman incl. 10-bit codes & repeat 16/17/18): "MorrowMorrow!bc"
        let mut stream = Vec::new();
        let mut bb = 0u64;
        let mut bc = 0u8;

        // Block 1: Stored "Hello"
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 0, 1); // BFINAL = 0
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 0, 2); // BTYPE = 00
        flush_bits(&mut stream, &mut bb, &mut bc);
        stream.extend_from_slice(&5u16.to_le_bytes());
        stream.extend_from_slice(&(!5u16).to_le_bytes());
        stream.extend_from_slice(b"Hello");

        // Block 2: Fixed Huffman ", "
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 0, 1); // BFINAL = 0
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 1, 2); // BTYPE = 01
        let write_fixed_lit = |s: &mut Vec<u8>, b: &mut u64, cnt: &mut u8, sym: u16| match sym {
            0..=143 => write_msb_code(s, b, cnt, u32::from(0x30 + sym), 8),
            256..=279 => write_msb_code(s, b, cnt, u32::from(sym - 256), 7),
            _ => unreachable!(),
        };
        write_fixed_lit(&mut stream, &mut bb, &mut bc, u16::from(b','));
        write_fixed_lit(&mut stream, &mut bb, &mut bc, u16::from(b' '));
        write_fixed_lit(&mut stream, &mut bb, &mut bc, 256);

        // Block 3: Dynamic Huffman (complete 10-bit lit tree + 1-bit dist tree)
        // Lit lengths (261 entries):
        //   'o'(111):1, 'r'(114):2, 'M'(77):3, 'w'(119):4, EOB(256):5, LEN6(260):6,
        //   '!'(33):7, '?'(63):8, 'a'(97):9, 'b'(98):10, 'c'(99):10
        // Canonical lit codes assigned in symbol order per length:
        //   len 1: 111('o') -> 0
        //   len 2: 114('r') -> 10
        //   len 3: 77('M')  -> 110
        //   len 4: 119('w') -> 1110
        //   len 5: 256(EOB) -> 11110
        //   len 6: 260(LEN6)-> 111110
        //   len 7: 33('!')  -> 1111110
        //   len 8: 63('?')  -> 11111110
        //   len 9: 97('a')  -> 111111110
        //   len 10: 98('b') -> 1111111110, 99('c') -> 1111111111
        // CL symbols (16 symbols all length 4 -> complete):
        //   0..=12, 16, 17, 18 (CL canonical codes 0..15 in ascending symbol order)
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 1, 1); // BFINAL = 1
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 2, 2); // BTYPE = 10
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 4, 5); // HLIT = 4 (261 lit)
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 4, 5); // HDIST = 4 (5 dist)
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 15, 4); // HCLEN = 15 (all 19)

        let cl_idx = |sym: usize| -> u32 {
            match sym {
                0..=12 => sym as u32,
                16 => 13,
                17 => 14,
                18 => 15,
                _ => unreachable!(),
            }
        };
        for &cl_sym in &CL_ORDER {
            let len = if cl_sym <= 12 || cl_sym >= 16 { 4u32 } else { 0u32 };
            write_bits_lsb(&mut stream, &mut bb, &mut bc, len, 3);
        }

        // Encode 261 lit lengths + 5 dist lengths (all 0 except idx 4 = len 1):
        // 0..33 (33 zeros)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(18), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 33 - 11, 7);
        // 33 ('!'): 7
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(7), 4);
        // 34..63 (29 zeros)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(18), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 29 - 11, 7);
        // 63 ('?'): 8
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(8), 4);
        // 64..77 (13 zeros)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(18), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 13 - 11, 7);
        // 77 ('M'): 3
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(3), 4);
        // 78..97 (19 zeros)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(18), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 19 - 11, 7);
        // 97 ('a'): 9, 98 ('b'): 10, 99 ('c'): 10 (use repeat 16 for 10? Need >=3, write directly)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(9), 4);
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(10), 4);
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(10), 4);
        // 100..111 (11 zeros)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(18), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 0, 7);
        // 111 ('o'): 1
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(1), 4);
        // 112, 113: 0, 0
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(0), 4);
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(0), 4);
        // 114 ('r'): 2
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(2), 4);
        // 115..119 (4 zeros via sym 17)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(17), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 4 - 3, 3);
        // 119 ('w'): 4
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(4), 4);
        // 120..256 (136 zeros)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(18), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 136 - 11, 7);
        // 256 (EOB): 5
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(5), 4);
        // 257..260 (3 zeros via sym 17)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(17), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 0, 3);
        // 260 (LEN6): 6
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(6), 4);
        // Dist 0..4: 0 (via sym 17: 3 zeros + 1 zero)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(17), 4);
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 0, 3);
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(0), 4);
        // Dist 4: 1 (single-code distance tree)
        write_msb_code(&mut stream, &mut bb, &mut bc, cl_idx(1), 4);

        // Emit "Morrow", then backref (LEN6=260, DIST4+extra 1 -> dist 6), then "!bc", then EOB:
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b110, 3); // 'M'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b0, 1); // 'o'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b10, 2); // 'r'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b10, 2); // 'r'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b0, 1); // 'o'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b1110, 4); // 'w'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b111110, 6); // LEN6 (260)
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b0, 1); // dist sym 4
        write_bits_lsb(&mut stream, &mut bb, &mut bc, 1, 1); // dist extra = 1 -> 5+1=6
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b1111110, 7); // '!'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b1111111110, 10); // 'b'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b1111111111, 10); // 'c'
        write_msb_code(&mut stream, &mut bb, &mut bc, 0b11110, 5); // EOB
        flush_bits(&mut stream, &mut bb, &mut bc);

        let expected = b"Hello, MorrowMorrow!bc";
        let decoded = inflate_raw_bounded(
            Cursor::new(&stream),
            stream.len() as u64,
            expected.len() as u64,
        )
        .unwrap();
        assert_eq!(decoded, expected);

        // Reject trailing garbage byte inside compressed_len
        let mut with_trailing = stream.clone();
        with_trailing.push(0x00);
        assert!(inflate_raw_bounded(
            Cursor::new(&with_trailing),
            with_trailing.len() as u64,
            expected.len() as u64,
        )
        .is_err());

        // Reject output exceeding expected_uncompressed_len
        assert!(inflate_raw_bounded(
            Cursor::new(&stream),
            stream.len() as u64,
            (expected.len() - 1) as u64,
        )
        .is_err());
    }
}
