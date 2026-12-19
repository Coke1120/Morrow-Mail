use std::sync::OnceLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::js;

#[derive(Clone, Copy)]
pub enum PathStyle {
    Posix,
    Windows,
}

impl PathStyle {
    pub const fn native() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Posix
        }
    }

    fn separator(self, c: char) -> bool {
        c == '/' || (matches!(self, Self::Windows) && c == '\\')
    }

    pub fn is_absolute(self, path: &str) -> bool {
        let separator = |c| self.separator(c);
        path.starts_with(separator)
            || (matches!(self, Self::Windows) && drive(path) && path[2..].starts_with(separator))
    }

    pub fn basename(self, path: &str) -> &str {
        let path = if matches!(self, Self::Windows) && drive(path) {
            &path[2..]
        } else {
            path
        };
        path.trim_end_matches(|c| self.separator(c))
            .rsplit(|c| self.separator(c))
            .next()
            .unwrap_or_default()
    }
}

fn drive(path: &str) -> bool {
    matches!(path.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':', ..])
}

pub(crate) fn device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let lower = stem.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) || lower
        .strip_prefix("com")
        .or_else(|| lower.strip_prefix("lpt"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

pub(crate) fn controls() -> &'static Regex {
    static CONTROLS: OnceLock<Regex> = OnceLock::new();
    CONTROLS.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}]").expect("control and format categories"))
}

pub(crate) fn portable_leaf(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        && !controls().is_match(name)
        && !device_name(name)
        && !name.ends_with(['.', ' '])
}

pub fn parts(original: &str) -> (&str, &str) {
    static SUFFIX: OnceLock<Regex> = OnceLock::new();
    let suffix = SUFFIX.get_or_init(|| {
        Regex::new(r"(?i)(?:\.tar\.(?:gz|bz2|xz|zst)|\.[\p{L}\p{N}][\p{L}\p{M}\p{N}+-]{0,15})\z")
            .expect("attachment suffix pattern")
    });
    let name = if original.is_empty() {
        "attachment"
    } else {
        original
    };
    suffix
        .find(name)
        .filter(|m| m.start() > 0)
        .map_or((name, ""), |m| name.split_at(m.start()))
}

fn basename_okay(name: &str) -> bool {
    name.len() <= 240 && name == js::trim(name) && portable_leaf(name)
}

pub fn proposed(stem: &str, original: &str) -> Option<String> {
    let (original_stem, suffix) = parts(original);
    let suffix_lower = suffix.to_lowercase();
    let original_repeats_suffix =
        !suffix.is_empty() && original_stem.to_lowercase().ends_with(&suffix_lower);
    if !basename_okay(stem)
        || (!suffix.is_empty()
            && !original_repeats_suffix
            && stem.to_lowercase().ends_with(&suffix_lower))
    {
        return None;
    }
    let name = format!("{stem}{suffix}");
    (basename_okay(&name) && (!suffix.is_empty() || parts(&name).1.is_empty())).then_some(name)
}

pub fn native_selection(basename: &str, original: &str) -> bool {
    if !basename_okay(basename) {
        return false;
    }
    let (_, suffix) = parts(original);
    if suffix.is_empty() {
        return parts(basename).1.is_empty();
    }
    basename
        .strip_suffix(suffix)
        .and_then(|stem| proposed(stem, original))
        .as_deref()
        == Some(basename)
}

pub fn native_target(target: &str, original: &str, style: PathStyle) -> bool {
    style.is_absolute(target) && native_selection(style.basename(target), original)
}

pub(crate) fn trim_to_bytes(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(crate) fn normalize_leaf_parts(raw_name: &str, normalize_nfc: bool) -> (String, String) {
    let clean = controls().replace_all(raw_name, "");
    let basename = PathStyle::Windows
        .basename(&clean)
        .replace(['<', '>', ':', '"', '|', '?', '*'], "_");
    let trimmed = js::trim(&basename).trim_end_matches(['.', ' ']);
    let mut name: String = if normalize_nfc {
        trimmed.nfc().collect()
    } else {
        trimmed.to_owned()
    };
    if name.is_empty() {
        name = "attachment".into();
    }
    if device_name(&name) {
        name.insert(0, '_');
    }
    let dot = name
        .rfind('.')
        .filter(|&i| i > 0 && name.len() - i <= 16)
        .unwrap_or(name.len());
    (name[..dot].to_owned(), name[dot..].to_owned())
}

pub(crate) fn fit_leaf(stem: &str, extension: &str, suffix: &str, max_bytes: usize) -> String {
    let room = max_bytes.saturating_sub(suffix.len() + extension.len());
    let clipped = |limit: usize| {
        let part = trim_to_bytes(stem, limit).trim_end_matches(['.', ' ']);
        if part.is_empty() {
            trim_to_bytes("attachment", limit)
        } else {
            part
        }
    };
    let candidate = format!("{}{suffix}{extension}", clipped(room));
    if device_name(&candidate) {
        format!("_{}{suffix}{extension}", clipped(room.saturating_sub(1)))
    } else {
        candidate
    }
}

pub(crate) fn sanitize_leaf(raw_name: &str, max_bytes: usize) -> String {
    let (stem, extension) = normalize_leaf_parts(raw_name, false);
    let candidate = fit_leaf(&stem, &extension, "", max_bytes);
    if candidate.is_empty() {
        "attachment".into()
    } else {
        candidate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r18_repeated_suffix_stems_accepted_while_blocking_accidental_double_extension() {
        for (original, stem, expected) in [
            ("release-v1.0.0", "release-v1.0", "release-v1.0.0"),
            ("release-v1.0.0", "release-v2.0", "release-v2.0.0"),
            ("report.2026.04.04", "report.2026.04", "report.2026.04.04"),
            ("invoice.pdf.pdf", "invoice.pdf", "invoice.pdf.pdf"),
            ("invoice.pdf.pdf", "copy.PDF", "copy.PDF.pdf"),
            (
                "archive.tar.gz.tar.gz",
                "archive.tar.gz",
                "archive.tar.gz.tar.gz",
            ),
        ] {
            assert_eq!(
                proposed(stem, original).as_deref(),
                Some(expected),
                "proposed({stem:?}, {original:?})"
            );
            assert!(
                native_selection(expected, original),
                "native_selection({expected:?}, {original:?})"
            );
        }

        // Accidental double extension on ordinary single-suffix original stays rejected
        assert_eq!(proposed("data.csv", "data.CSV"), None);
        assert!(!native_selection("data.csv", "data.CSV"));
        assert!(!native_selection("data.csv.CSV", "data.CSV"));

        // Safety checks remain enforced even when original repeats suffix
        assert_eq!(proposed("CON.pdf", "invoice.pdf.pdf"), None);
        assert_eq!(proposed("bad/name.pdf", "invoice.pdf.pdf"), None);
        assert_eq!(proposed("bad\u{202e}.pdf", "invoice.pdf.pdf"), None);
        assert!(!native_selection("invoice.pdf.PDF", "invoice.pdf.pdf"));
        assert!(!native_selection("evil.exe", "invoice.pdf.pdf"));
    }
}
