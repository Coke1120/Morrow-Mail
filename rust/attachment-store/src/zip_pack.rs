use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Write};

use zip::{write::SimpleFileOptions, CompressionMethod, DateTime, ZipWriter};

use crate::{Error, FILE_BYTES, ZIP_BYTES};

const NAME_LIMIT: usize = 120;
const MAX_ENTRIES: usize = u16::MAX as usize;

pub struct ZipPart {
    pub name: String,
    pub data: Vec<u8>,
}

fn forbidden(c: char) -> bool {
    c <= '\u{1f}' || r#"\/:*?"<>|"#.contains(c)
}

fn is_windows_device(name: &str) -> bool {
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
    let mut clipped = format!("{}{ext}", clip_utf16(base, max_units));
    clipped.truncate(clipped.trim_end_matches([' ', '.']).len());
    if clipped.is_empty() {
        "attachment".into()
    } else {
        clipped
    }
}

fn clip_utf16(text: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (idx, ch) in text.char_indices() {
        let next = units + ch.len_utf16();
        if next > max_units {
            return &text[..idx];
        }
        units = next;
    }
    text
}

pub fn safe_zip_name(
    raw: &str,
    used: &mut HashSet<String>,
    next: &mut HashMap<String, usize>,
) -> String {
    let raw_base = raw
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or("");
    let cleaned: String = raw_base
        .chars()
        .filter(|&c| c > '\u{1f}')
        .map(|c| if forbidden(c) { '_' } else { c })
        .collect();
    let mut base = cleaned
        .trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
        .trim_end_matches([' ', '.'])
        .to_owned();
    if base.is_empty() {
        base = "attachment".into();
    }
    if is_windows_device(&base) {
        base.insert(0, '_');
    }
    if base.encode_utf16().count() > NAME_LIMIT {
        let ext = base
            .rfind('.')
            .filter(|&dot| dot > 0)
            .map_or("", |dot| &base[dot..]);
        let ext = if ext.encode_utf16().count() <= 16 {
            ext
        } else {
            ""
        };
        let room = NAME_LIMIT.saturating_sub(ext.encode_utf16().count());
        let candidate = fit_clipped_base(&base, ext, room);
        base = if is_windows_device(&candidate) {
            format!("_{}", fit_clipped_base(&base, ext, room.saturating_sub(1)))
        } else {
            candidate
        };
    }
    let key = base.to_lowercase();
    if used.insert(key.clone()) {
        return base;
    }
    let dot = base.rfind('.').filter(|&dot| dot > 0).unwrap_or(base.len());
    let (stem, ext) = base.split_at(dot);
    let index = next.entry(key).or_insert(2);
    loop {
        let suffix = format!("-{index}");
        *index += 1;
        let remaining = NAME_LIMIT.saturating_sub(suffix.len());
        let ext = clip_utf16(ext, remaining.saturating_sub(1));
        let stem = clip_utf16(stem, remaining.saturating_sub(ext.encode_utf16().count()));
        let mut candidate = format!("{stem}{suffix}{ext}");
        candidate.truncate(candidate.trim_end_matches([' ', '.']).len());
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
}

pub fn zip_download_name(subject: &str) -> String {
    let cleaned: String = subject
        .chars()
        .map(|c| {
            if c <= '\u{1f}' || r#"\/:*?"<>|"#.contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let base = if collapsed.is_empty() || collapsed == "." || collapsed == ".." {
        "attachments".to_string()
    } else {
        let clipped: String = collapsed.chars().take(80).collect();
        let trimmed = clipped.trim_end_matches(['.', ' ']).trim();
        if trimmed.is_empty() {
            "attachments".to_string()
        } else {
            trimmed.to_string()
        }
    };
    format!("{base}.zip")
}

pub fn pack_parts(
    parts: &[ZipPart],
    mut is_cancelled: impl FnMut() -> bool,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<Vec<u8>, Error> {
    if parts.len() > MAX_ENTRIES {
        return Err(Error::new(
            "too-large",
            "These attachments are too large to save as one ZIP.",
        ));
    }
    let mut total_uncompressed = 0usize;
    for part in parts {
        if part.data.len() > FILE_BYTES {
            return Err(Error::new(
                "too-large",
                "This attachment exceeds the 64 MiB download limit.",
            ));
        }
        total_uncompressed = total_uncompressed.saturating_add(part.data.len());
        if total_uncompressed > ZIP_BYTES {
            return Err(Error::new(
                "too-large",
                "These files exceed the 128 MiB combined download limit. Save them separately.",
            ));
        }
    }

    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .last_modified_time(DateTime::default());
    let mut used = HashSet::new();
    let mut next = HashMap::new();
    let total = parts.len();
    for (idx, part) in parts.iter().enumerate() {
        if is_cancelled() {
            return Err(Error::new("cancelled", "cancelled"));
        }
        let name = safe_zip_name(&part.name, &mut used, &mut next);
        archive
            .start_file(name, options)
            .map_err(|_| Error::new("attachment", "Failed to create ZIP archive entry."))?;
        archive
            .write_all(&part.data)
            .map_err(|_| Error::new("attachment", "Failed to write ZIP archive entry."))?;
        on_progress(idx + 1, total);
    }
    if is_cancelled() {
        return Err(Error::new("cancelled", "cancelled"));
    }
    let bytes = archive
        .finish()
        .map_err(|_| Error::new("attachment", "Failed to finalize ZIP archive."))?
        .into_inner();
    if bytes.len() > ZIP_BYTES + 64 * 1024 {
        return Err(Error::new(
            "too-large",
            "These files exceed the combined ZIP limit.",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r11_safe_zip_name_never_splits_utf16_surrogate_pairs() {
        let mut used = HashSet::new();
        let mut next = HashMap::new();

        let odd_emoji_stem = format!("{}\u{1F600}.pdf", "a".repeat(115));
        let clipped = safe_zip_name(&odd_emoji_stem, &mut used, &mut next);
        assert!(
            !clipped.contains('\u{FFFD}'),
            "got replacement char: {clipped}"
        );
        assert!(clipped.encode_utf16().count() <= NAME_LIMIT);
        assert_eq!(clipped, format!("{}.pdf", "a".repeat(115)));

        let long_emoji = format!("a{}.pdf", "\u{1F600}".repeat(60));
        let name1 = safe_zip_name(&long_emoji, &mut used, &mut next);
        let name2 = safe_zip_name(&long_emoji, &mut used, &mut next);
        for candidate in [&name1, &name2] {
            assert!(
                !candidate.contains('\u{FFFD}'),
                "got replacement char in {candidate}"
            );
            assert!(candidate.encode_utf16().count() <= NAME_LIMIT);
        }
        assert_ne!(name1, name2);

        let long_emoji_ext = format!("n.{}", "\u{1F600}".repeat(60));
        let ext1 = safe_zip_name(&long_emoji_ext, &mut used, &mut next);
        let ext2 = safe_zip_name(&long_emoji_ext, &mut used, &mut next);
        for candidate in [&ext1, &ext2] {
            assert!(
                !candidate.contains('\u{FFFD}'),
                "got replacement char in {candidate}"
            );
            assert!(candidate.encode_utf16().count() <= NAME_LIMIT);
        }
        assert_ne!(ext1, ext2);
    }

    #[test]
    fn r13_clipped_windows_device_name_reserves_prefix_unit_within_120_limit() {
        let mut used = HashSet::new();
        let mut next = HashMap::new();

        for raw in [
            format!("CON{}a.txt", " ".repeat(115)),
            format!("PRN{}a.txt", " ".repeat(113)),
            format!("COM1{}a.txt", " ".repeat(112)),
            format!("CON{}😀.txt", " ".repeat(112)),
        ] {
            let out = safe_zip_name(&raw, &mut used, &mut next);
            assert!(
                out.encode_utf16().count() <= NAME_LIMIT,
                "{out} exceeded {NAME_LIMIT} UTF-16 units ({})",
                out.encode_utf16().count()
            );
            assert!(!is_windows_device(&out), "still device name: {out}");
            assert!(out.starts_with('_'), "expected '_' prefix: {out}");
            assert!(!out.contains('\u{FFFD}'));
        }

        // Duplicate collision stays within 120 UTF-16 units
        let mut dup_used = HashSet::new();
        let mut dup_next = HashMap::new();
        let dup_raw = format!("CON{}a.txt", " ".repeat(115));
        let first_dup = safe_zip_name(&dup_raw, &mut dup_used, &mut dup_next);
        assert_eq!(first_dup.encode_utf16().count(), NAME_LIMIT);
        let dup = safe_zip_name(&dup_raw, &mut dup_used, &mut dup_next);
        assert!(dup.encode_utf16().count() <= NAME_LIMIT);
        assert!(dup.ends_with("-2.txt"));
        assert!(!is_windows_device(&dup));

        // Negative: ordinary non-device long filename keeps full 120-unit budget without '_' prefix
        let normal = safe_zip_name(&format!("{}a.txt", "b".repeat(120)), &mut used, &mut next);
        assert!(!normal.starts_with('_'));
        assert_eq!(normal.encode_utf16().count(), NAME_LIMIT);
    }
}
