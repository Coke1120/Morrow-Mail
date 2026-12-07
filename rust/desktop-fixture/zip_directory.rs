//! Read only central-directory names and sizes, using the Node preview's limits and error messages.
#[path = "../zip-crc32/src/crc.rs"]
mod crc;

use serde_json::{json, Value};

pub(super) const MAX_BYTES: u32 = 16 * 1024 * 1024;
pub(super) const TOO_LARGE: &str = "This file exceeds the 16 MiB preview limit.";
const MALFORMED: &str = "This ZIP directory is missing or malformed.";
const UNSUPPORTED: &str = "Encrypted, split and ZIP64 archives cannot be previewed.";
const LIMIT: &str =
    "This ZIP exceeds the preview limit of 250 entries or 1 MiB of directory metadata.";
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■ ";

fn u16_at(bytes: &[u8], offset: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[offset], bytes[offset + 1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("fixed header field"),
    )
}

fn unicode_path<'a>(mut extra: &'a [u8], original: &[u8]) -> Option<&'a str> {
    let mut checksum = None;
    while extra.len() >= 4 {
        let end = 4 + u16_at(extra, 2);
        let field = extra.get(4..end)?;
        if u16_at(extra, 0) == 0x7075
            && field.len() > 5
            && field[0] == 1
            && u32_at(field, 1) == *checksum.get_or_insert_with(|| !crc::update(u32::MAX, original))
        {
            if let Ok(name) = std::str::from_utf8(&field[5..]) {
                if !name.starts_with('\u{feff}') && !name.contains('\0') {
                    return Some(name);
                }
            }
        }
        extra = &extra[end..];
    }
    None
}

pub(super) fn read(raw: &[u8]) -> Result<Value, &'static str> {
    if raw.len() > MAX_BYTES as usize {
        return Err(TOO_LARGE);
    }
    let last = raw.len().checked_sub(22).ok_or(MALFORMED)?;
    let end = (last.saturating_sub(65535)..=last)
        .rev()
        .find(|&pos| {
            u32_at(raw, pos) == 0x06054b50 && pos + 22 + u16_at(raw, pos + 20) == raw.len()
        })
        .ok_or(MALFORMED)?;
    let total = u16_at(raw, end + 10);
    let size = u32_at(raw, end + 12);
    let start = u32_at(raw, end + 16);
    if u32_at(raw, end + 4) != 0
        || u16_at(raw, end + 8) != total
        || total == 0xffff
        || size == u32::MAX
        || start == u32::MAX
    {
        return Err(UNSUPPORTED);
    }
    if total > 250 || size > 1024 * 1024 {
        return Err(LIMIT);
    }
    if end.checked_sub(size as usize) != Some(start as usize) {
        return Err(MALFORMED);
    }
    let legacy: Vec<char> = CP437_HIGH.chars().collect();
    let mut entries = Vec::with_capacity(total);
    let mut directory = &raw[start as usize..end];
    for _ in 0..total {
        if directory.len() < 46 || u32_at(directory, 0) != 0x02014b50 {
            return Err(MALFORMED);
        }
        let flags = u16_at(directory, 8);
        let compressed = u32_at(directory, 20);
        let bytes = u32_at(directory, 24);
        let local = u32_at(directory, 42);
        if flags & 0x2041 != 0
            || u16_at(directory, 34) != 0
            || [compressed, bytes, local].contains(&u32::MAX)
        {
            return Err(UNSUPPORTED);
        }
        let name_end = 46 + u16_at(directory, 28);
        let extra_end = name_end + u16_at(directory, 30);
        let next = extra_end + u16_at(directory, 32);
        if name_end == 46
            || next > directory.len()
            || u64::from(local) + 30 + u64::from(compressed) > u64::from(start)
        {
            return Err(MALFORMED);
        }
        let original = &directory[46..name_end];
        let name = if let Some(name) = unicode_path(&directory[name_end..extra_end], original) {
            name.to_owned()
        } else if flags & 0x800 != 0 {
            let name = std::str::from_utf8(original).map_err(|_| MALFORMED)?;
            name.strip_prefix('\u{feff}').unwrap_or(name).to_owned()
        } else {
            original
                .iter()
                .map(|&byte| {
                    if byte < 128 {
                        char::from(byte)
                    } else {
                        legacy[usize::from(byte - 128)]
                    }
                })
                .collect()
        };
        if name.is_empty() || name.contains('\0') {
            return Err(MALFORMED);
        }
        entries.push(json!({ "name": name, "bytes": bytes }));
        directory = &directory[next..];
    }
    if !directory.is_empty() {
        return Err(MALFORMED);
    }
    Ok(json!({ "type": "zip", "entries": entries }))
}
