#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::process::ExitCode;

const LIMIT: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Charset {
    Utf8,
    Windows1252,
}

fn charset(label: &str) -> Option<Charset> {
    match label.to_ascii_lowercase().as_str() {
        "utf-8" | "utf8" | "utf_8" => Some(Charset::Utf8),
        "windows-1252" | "cp1252" | "iso-8859-1" | "iso8859-1" | "latin1" | "ascii"
        | "us-ascii" => Some(Charset::Windows1252),
        _ => None,
    }
}

fn decode(bytes: &[u8], charset: Charset, strip_bom: bool) -> (Cow<'_, str>, bool) {
    if charset == Charset::Utf8 {
        let bytes = if strip_bom {
            bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
        } else {
            bytes
        };
        let text = String::from_utf8_lossy(bytes);
        let lossy = matches!(text, Cow::Owned(_));
        return (text, lossy);
    }

    // libmime maps ISO-8859-1 to Windows-1252. Preserve iconv-lite's undefined-byte replacements.
    let extended = [
        '€', '�', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '�', 'Ž', '�', '�', '‘',
        '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '�', 'ž', 'Ÿ',
    ];
    let text: String = bytes
        .iter()
        .map(|&byte| match byte {
            0x80..=0x9f => extended[(byte - 0x80) as usize],
            _ => char::from(byte),
        })
        .collect();
    let lossy = text.contains('�');
    (Cow::Owned(text), lossy)
}

fn base64(payload: &str) -> Vec<u8> {
    let mut output = Vec::with_capacity(payload.len() * 3 / 4);
    // libbase64 also accepts a run of independently padded segments.
    for segment in payload.split('=') {
        let (mut bits, mut buffer) = (0, 0u8);
        for byte in segment.bytes() {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => continue,
            };
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                output.push((buffer << (6 - bits)) | (value >> bits));
            }
            buffer = (buffer << 6) | value;
        }
    }
    output
}

fn quoted(payload: &str) -> Vec<u8> {
    let mut output = Vec::with_capacity(payload.len());
    let mut remaining = payload.as_bytes();
    while let [first, tail @ ..] = remaining {
        if let [b'=', high, low, rest @ ..] = remaining {
            if let (Some(high), Some(low)) = (
                char::from(*high).to_digit(16),
                char::from(*low).to_digit(16),
            ) {
                output.push((high * 16 + low) as u8);
                remaining = rest;
                continue;
            }
        }
        output.push(if *first == b'_' { b' ' } else { *first });
        remaining = tail;
    }
    output
}

fn word(input: &str) -> Option<(Charset, u8, &str, &str)> {
    let (label, rest) = input.strip_prefix("=?")?.split_once('?')?;
    let (transfer, rest) = rest.split_once('?')?;
    let transfer = match transfer.as_bytes() {
        [b'B' | b'b'] => b'B',
        [b'Q' | b'q'] => b'Q',
        _ => return None,
    };
    let (payload, rest) = rest.split_once("?=")?;
    if payload.contains('?')
        || (transfer == b'Q' && payload.bytes().any(|b| b.is_ascii_whitespace()))
    {
        return None;
    }
    Some((charset(label)?, transfer, payload, rest))
}

fn header(input: &str) -> Option<String> {
    // shortcut: non-ASCII text and legacy encoded-word syntax use libmime until parity is covered.
    if !input
        .bytes()
        .all(|b| matches!(b, b'\t' | b'\r' | b'\n' | b' '..=b'~'))
    {
        return None;
    }
    let mut remaining = input;
    let mut output = String::with_capacity(input.len());
    while let Some(start) = remaining.find("=?") {
        output.push_str(&remaining[..start]);
        let (charset, transfer, payload, tail) = word(&remaining[start..])?;
        let mut joined = String::from(payload);
        remaining = tail;
        loop {
            let next = remaining.trim_start_matches([' ', '\t', '\r', '\n']);
            if !next.starts_with("=?") {
                break;
            }
            let (next_charset, next_transfer, payload, tail) = word(next)?;
            if (next_charset, next_transfer) != (charset, transfer) {
                remaining = next;
                break;
            }
            joined.push_str(payload);
            remaining = tail;
        }
        let bytes = if transfer == b'B' {
            base64(&joined)
        } else {
            quoted(&joined)
        };
        output.push_str(&decode(&bytes, charset, false).0);
    }
    output.push_str(remaining);
    Some(output)
}

fn run(args: &[String], input: &[u8], mut output: impl Write) -> Option<()> {
    let (text, lossy) = match args {
        [op] if op == "header" => (Cow::Owned(header(std::str::from_utf8(input).ok()?)?), false),
        [op, label] if op == "body" => decode(input, charset(label)?, true),
        _ => return None,
    };
    output.write_all(b"MD1:").ok()?;
    output.write_all(if lossy { b"1" } else { b"0" }).ok()?;
    output.write_all(text.as_bytes()).ok()
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mut input = Vec::new();
    if io::stdin()
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut input)
        .is_err()
        || input.len() > LIMIT
    {
        return ExitCode::FAILURE;
    }
    match run(&args, &input, io::stdout().lock()) {
        Some(()) => ExitCode::SUCCESS,
        None => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_body_diagnostics() {
        assert_eq!(
            decode(b"\xef\xbb\xbf\xef\xbf\xbd", Charset::Utf8, true),
            ("�".into(), false)
        );
        assert_eq!(decode(b"\xf0\x9f", Charset::Utf8, true), ("�".into(), true));
        assert_eq!(
            decode(&[0x80, 0x81, 0xe9], Charset::Windows1252, true),
            ("€�é".into(), true)
        );
    }

    #[test]
    fn joins_encoded_words_before_charset_decoding() {
        assert_eq!(
            header("Subject: =?UTF-8?B?5Lk=?=\r\n =?utf8?B?iw==?=").as_deref(),
            Some("Subject: 之")
        );
        assert_eq!(
            header("=?utf-8?Q?=C?= =?UTF-8?Q?3=A9?=").as_deref(),
            Some("é")
        );
    }

    #[test]
    fn defers_unknown_or_unhandled_headers() {
        assert_eq!(header("=?big5?Q?=A4=A4?="), None);
        assert_eq!(header("=?utf-8?Q?= C3=A9?="), None);
        assert_eq!(header("=?utf-8?Q?unfinished"), None);
    }
}
