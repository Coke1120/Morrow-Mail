#![forbid(unsafe_code)]

use std::{
    collections::{HashMap, HashSet},
    io::{self, BufReader, BufWriter, Cursor, Read, Write},
    process::ExitCode,
};
use unicode_normalization::UnicodeNormalization;
use zip::{write::SimpleFileOptions, CompressionMethod, DateTime, ZipArchive, ZipWriter};

const FILE: usize = 64 * 1024 * 1024;
const TOTAL: usize = 128 * 1024 * 1024;
const DIRECTORY: usize = 32 * 1024 * 1024;
const WIRE: usize = 192 * 1024 * 1024;
const ENTRIES: usize = u16::MAX as usize;
const NAME_INPUT: usize = 4096;
const NAME_UNITS: usize = 120;

#[derive(Debug)]
enum Error {
    Invalid,
    TooLarge,
    Io,
}

impl From<io::Error> for Error {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}

type Result<T> = std::result::Result<T, Error>;

fn u32_from(input: &mut impl Read) -> Result<u32> {
    let mut word = [0; 4];
    input.read_exact(&mut word).map_err(|_| Error::Invalid)?;
    Ok(u32::from_le_bytes(word))
}

fn frame(input: &mut impl Read, limit: usize, wire_remaining: &mut usize) -> Result<Vec<u8>> {
    let payload_budget = wire_remaining.checked_sub(4).ok_or(Error::TooLarge)?;
    let size = u32_from(input)? as usize;
    if size > limit || size > payload_budget {
        return Err(Error::TooLarge);
    }
    let mut data = vec![0; size];
    input.read_exact(&mut data).map_err(|_| Error::Invalid)?;
    *wire_remaining = payload_budget - size;
    Ok(data)
}

fn is_stripped_control(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
}

fn forbidden(c: char) -> bool {
    is_stripped_control(c) || r#"\/:*?"<>|"#.contains(c)
}

fn dedup_key(name: &str) -> String {
    name.nfc()
        .collect::<String>()
        .to_lowercase()
        .nfc()
        .collect()
}

fn device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        upper.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn fit_clipped_base(base: &str, ext: &str, max_units: usize) -> String {
    let mut clipped = format!("{}{ext}", clip(base, max_units));
    clipped.truncate(clipped.trim_end_matches([' ', '.']).len());
    if clipped.is_empty() {
        "attachment".into()
    } else {
        clipped
    }
}

fn clip(text: &str, units: usize) -> &str {
    let mut used = 0;
    let mut byte_end = 0;
    for (idx, ch) in text.char_indices() {
        let len = ch.len_utf16();
        if used + len > units {
            break;
        }
        used += len;
        byte_end = idx + ch.len_utf8();
    }
    &text[..byte_end]
}

fn export_name(raw: &str, used: &mut HashSet<String>, next: &mut HashMap<String, usize>) -> String {
    let raw_base = raw
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or("");
    let cleaned: String = raw_base
        .chars()
        .filter(|&c| !is_stripped_control(c))
        .map(|c| if forbidden(c) { '_' } else { c })
        .collect();
    let mut base = cleaned
        .trim_matches(|c: char| c.is_whitespace())
        .trim_end_matches([' ', '.'])
        .to_owned();
    if base.is_empty() {
        base = "attachment".into();
    }
    if device(&base) {
        base.insert(0, '_');
    }
    if base.encode_utf16().count() > NAME_UNITS {
        let ext = base
            .rfind('.')
            .filter(|&dot| dot > 0)
            .map_or("", |dot| &base[dot..]);
        let ext = if ext.encode_utf16().count() <= 16 {
            ext
        } else {
            ""
        };
        let room = NAME_UNITS.saturating_sub(ext.encode_utf16().count());
        let candidate = fit_clipped_base(&base, ext, room);
        base = if device(&candidate) {
            format!("_{}", fit_clipped_base(&base, ext, room.saturating_sub(1)))
        } else {
            candidate
        };
    }
    let key = dedup_key(&base);
    if used.insert(key.clone()) {
        return base;
    }
    let dot = base.rfind('.').filter(|&dot| dot > 0).unwrap_or(base.len());
    let (stem, ext) = base.split_at(dot);
    let index = next.entry(key).or_insert(2);
    loop {
        let suffix = format!("-{index}");
        *index += 1;
        let remaining = NAME_UNITS.saturating_sub(suffix.len());
        let ext = clip(ext, remaining.saturating_sub(1));
        let stem = clip(stem, remaining.saturating_sub(ext.encode_utf16().count()));
        let mut candidate = format!("{stem}{suffix}{ext}");
        candidate.truncate(candidate.trim_end_matches([' ', '.']).len());
        if used.insert(dedup_key(&candidate)) {
            return candidate;
        }
    }
}

fn progress(done: usize, total: usize) {
    eprintln!("{done} {total}");
}

fn export(mut input: impl Read, mut output: impl Write, wire_limit: usize) -> Result<()> {
    let mut wire_remaining = wire_limit.checked_sub(8).ok_or(Error::TooLarge)?;
    let timestamp = u32_from(&mut input)?;
    let date = DateTime::try_from_msdos((timestamp >> 16) as u16, timestamp as u16)
        .map_err(|_| Error::Invalid)?;
    let count = u32_from(&mut input)? as usize;
    if count > ENTRIES {
        return Err(Error::TooLarge);
    }

    let mut remaining = TOTAL;
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .last_modified_time(date);
    let mut used = HashSet::new();
    let mut next = HashMap::new();
    for index in 0..count {
        let name = frame(&mut input, NAME_INPUT, &mut wire_remaining)?;
        let data = frame(&mut input, remaining.min(FILE), &mut wire_remaining)?;
        remaining -= data.len();
        let name = export_name(&String::from_utf8_lossy(&name), &mut used, &mut next);
        archive.start_file(name, options).map_err(|_| Error::Io)?;
        archive.write_all(&data)?;
        progress(index + 1, count);
    }
    if input.read(&mut [0])? != 0 {
        return Err(Error::Invalid);
    }
    let finished = archive.finish().map_err(|_| Error::Io)?.into_inner();
    if finished.len() > WIRE {
        return Err(Error::TooLarge);
    }
    output.write_all(&finished)?;
    Ok(())
}

fn classic_directory(bytes: &[u8]) -> Result<(usize, u64)> {
    let start = bytes.len().saturating_sub(22 + u16::MAX as usize);
    let tail = &bytes[start..];
    let end = tail
        .windows(22)
        .enumerate()
        .rfind(|&(index, header)| {
            header.starts_with(b"PK\x05\x06")
                && index + 22 + usize::from(u16::from_le_bytes([header[20], header[21]]))
                    == tail.len()
        })
        .map(|(index, _)| index)
        .ok_or(Error::Invalid)?;
    let footer_offset = start + end;
    if footer_offset >= 20 && bytes[footer_offset - 20..].starts_with(b"PK\x06\x07") {
        return Err(Error::Invalid);
    }
    let header = &tail[end..end + 22];
    let word = |i| u16::from_le_bytes([header[i], header[i + 1]]) as usize;
    let dword =
        |i| u32::from_le_bytes(header[i..i + 4].try_into().expect("fixed ZIP footer")) as usize;
    if dword(12) > DIRECTORY {
        return Err(Error::TooLarge);
    }
    if word(4) != 0
        || word(6) != 0
        || word(8) != word(10)
        || dword(16).checked_add(dword(12)) != Some(footer_offset)
        || dword(12) / 46 < word(10)
    {
        return Err(Error::Invalid);
    }
    Ok((word(10), dword(16) as u64))
}

fn import(input: impl Read, mut output: impl Write) -> Result<()> {
    let mut bytes = Vec::new();
    input.take((WIRE + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > WIRE {
        return Err(Error::TooLarge);
    }
    let (count, central_start) = classic_directory(&bytes)?;
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| Error::Invalid)?;
    // The library indexes by name, so exact duplicates would otherwise disappear.
    if archive.len() != count
        || archive.offset() != 0
        || archive.central_directory_start() != central_start
    {
        return Err(Error::Invalid);
    }

    let mut used = HashSet::new();
    let mut remaining = TOTAL;
    let mut wire_remaining = WIRE - 4;
    output.write_all(&(count as u32).to_le_bytes())?;
    for index in 0..count {
        let mut entry = archive.by_index(index).map_err(|_| Error::Invalid)?;
        let name = std::str::from_utf8(entry.name_raw()).map_err(|_| Error::Invalid)?;
        if !entry.is_file()
            || entry.encrypted()
            || entry
                .unix_mode()
                .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000))
            || !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
            || name.is_empty()
            || name.ends_with([' ', '.'])
            || name.chars().any(forbidden)
            || device(name)
            || !used.insert(dedup_key(name))
        {
            return Err(Error::Invalid);
        }
        let data_end = entry
            .data_start()
            .and_then(|start| start.checked_add(entry.compressed_size()));
        if !data_end.is_some_and(|end| end <= central_start) {
            return Err(Error::Invalid);
        }
        let size = usize::try_from(entry.size()).map_err(|_| Error::TooLarge)?;
        if name.len() > NAME_INPUT
            || size > FILE
            || size > remaining
            || name.len() + size + 8 > wire_remaining
        {
            return Err(Error::TooLarge);
        }
        let name = name.as_bytes().to_vec();
        let mut data = Vec::new();
        // One extra byte forces EOF and the library CRC check, and bounds an understated entry.
        (&mut entry)
            .take((size + 1) as u64)
            .read_to_end(&mut data)
            .map_err(|_| Error::Invalid)?;
        if data.len() != size {
            return Err(Error::Invalid);
        }

        remaining -= size;
        wire_remaining -= name.len() + size + 8;
        for value in [&name[..], &data] {
            output.write_all(&(value.len() as u32).to_le_bytes())?;
            output.write_all(value)?;
        }
        progress(index + 1, count);
    }
    Ok(())
}

fn main() -> ExitCode {
    let input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(io::stdout().lock());
    let result = match std::env::args().nth(1).as_deref() {
        Some("export") => export(input, &mut output, WIRE),
        Some("import") => import(input, &mut output),
        _ => Err(Error::Invalid),
    }
    .and_then(|()| output.flush().map_err(Error::from));
    ExitCode::from(match result {
        Ok(()) => 0,
        Err(Error::Invalid) => 2,
        Err(Error::TooLarge) => 3,
        Err(Error::Io) => 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_wire_budget_counts_headers_and_utf8_names() {
        let mut input = Vec::new();
        input.extend_from_slice(&0x0021_0000u32.to_le_bytes());
        input.extend_from_slice(&2u32.to_le_bytes());
        for (name, data) in [("報.txt", &b"data"[..]), ("b", &b""[..])] {
            for bytes in [name.as_bytes(), data] {
                input.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                input.extend_from_slice(bytes);
            }
        }

        let mut output = Vec::new();
        assert!(matches!(
            export(&input[..], &mut output, input.len() - 1),
            Err(Error::TooLarge)
        ));
        assert!(output.is_empty());
        export(&input[..], &mut output, input.len()).unwrap();
        assert_eq!(ZipArchive::new(Cursor::new(output)).unwrap().len(), 2);
    }

    #[test]
    fn names_are_flat_portable_and_unique() {
        let mut used = HashSet::new();
        let mut next = HashMap::new();
        for (raw, expected) in [
            ("../a.txt", "a.txt"),
            (r"folder\A.txt", "A-2.txt"),
            ("../CON.txt", "_CON.txt"),
            (".. ", "attachment"),
        ] {
            assert_eq!(export_name(raw, &mut used, &mut next), expected);
        }
    }

    #[test]
    fn clip_preserves_utf16_surrogate_pairs_without_replacement_chars() {
        let mut used = HashSet::new();
        let mut next = HashMap::new();
        let raw = format!("a{}.txt", "😀".repeat(59));
        let first = export_name(&raw, &mut used, &mut next);
        assert_eq!(first, format!("a{}.txt", "😀".repeat(57)));
        assert!(!first.contains('\u{fffd}'));
        assert!(first.encode_utf16().count() <= NAME_UNITS);

        let second = export_name(&raw, &mut used, &mut next);
        assert_eq!(second, format!("a{}-2.txt", "😀".repeat(56)));
        assert!(!second.contains('\u{fffd}'));
        assert!(second.encode_utf16().count() <= NAME_UNITS);

        assert_eq!(clip("😀.txt", 1), "");
    }

    #[test]
    fn clipped_windows_device_name_stays_within_utf16_limit() {
        let mut used = HashSet::new();
        let mut next = HashMap::new();

        for raw in [
            format!("CON{}a.txt", " ".repeat(115)),
            format!("LPT¹{}a.txt", " ".repeat(112)),
            format!("CON{}😀.txt", " ".repeat(112)),
        ] {
            let out = export_name(&raw, &mut used, &mut next);
            assert!(
                out.encode_utf16().count() <= NAME_UNITS,
                "{out} exceeded {NAME_UNITS} UTF-16 units ({})",
                out.encode_utf16().count()
            );
            assert!(!device(&out), "still device name: {out}");
            assert!(out.starts_with('_'), "expected '_' prefix: {out}");
            assert!(!out.contains('\u{fffd}'));
        }

        let mut dup_used = HashSet::new();
        let mut dup_next = HashMap::new();
        let dup_raw = format!("CON{}a.txt", " ".repeat(115));
        let first_dup = export_name(&dup_raw, &mut dup_used, &mut dup_next);
        assert_eq!(first_dup.encode_utf16().count(), NAME_UNITS);
        let dup = export_name(&dup_raw, &mut dup_used, &mut dup_next);
        assert!(dup.encode_utf16().count() <= NAME_UNITS);
        assert!(dup.ends_with("-2.txt"));
        assert!(!device(&dup));

        // Negative: non-device long name does not get prefixed
        let normal = export_name(&format!("{}a.txt", "b".repeat(120)), &mut used, &mut next);
        assert!(!normal.starts_with('_'));
        assert_eq!(normal.encode_utf16().count(), NAME_UNITS);
    }

    #[test]
    fn import_rejects_raw_windows_device_entry_name() {
        let mut buf = Vec::new();
        let mut writer = ZipWriter::new(Cursor::new(&mut buf));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer.start_file("CON.txt", options).unwrap();
        writer.write_all(b"x").unwrap();
        writer.finish().unwrap();

        let mut out = Vec::new();
        assert!(matches!(import(&buf[..], &mut out), Err(Error::Invalid)));
    }

    #[test]
    fn r18_export_and_import_filter_bidi_del_and_dedup_nfc_nfd() {
        let mut used = HashSet::new();
        let mut next = HashMap::new();
        assert_eq!(
            export_name("inv\u{202e}fdp.exe", &mut used, &mut next),
            "invfdp.exe"
        );
        assert_eq!(export_name("a\x7fb.txt", &mut used, &mut next), "ab.txt");
        assert_eq!(
            export_name("C\u{202e}ON\x7f.txt", &mut used, &mut next),
            "_CON.txt"
        );

        let nfc = export_name("caf\u{00e9}.txt", &mut used, &mut next);
        let nfd = export_name("cafe\u{0301}.txt", &mut used, &mut next);
        assert_eq!(nfc, "caf\u{00e9}.txt");
        assert!(nfd.ends_with("-2.txt"), "expected NFD dedup, got {nfd}");

        // import rejects BiDi control char in entry name
        for bad_name in ["inv\u{202e}fdp.exe", "notes\x7f.txt", "a\u{2066}b.txt"] {
            let mut buf = Vec::new();
            let mut writer = ZipWriter::new(Cursor::new(&mut buf));
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer.start_file(bad_name, options).unwrap();
            writer.write_all(b"x").unwrap();
            writer.finish().unwrap();
            let mut out = Vec::new();
            assert!(
                matches!(import(&buf[..], &mut out), Err(Error::Invalid)),
                "import must reject {bad_name:?}"
            );
        }

        // import rejects NFC/NFD colliding entries
        let mut buf = Vec::new();
        let mut writer = ZipWriter::new(Cursor::new(&mut buf));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer.start_file("caf\u{00e9}.txt", options).unwrap();
        writer.write_all(b"1").unwrap();
        writer.start_file("cafe\u{0301}.txt", options).unwrap();
        writer.write_all(b"2").unwrap();
        writer.finish().unwrap();
        let mut out = Vec::new();
        assert!(
            matches!(import(&buf[..], &mut out), Err(Error::Invalid)),
            "import must reject NFC/NFD colliding entries"
        );
    }
}
