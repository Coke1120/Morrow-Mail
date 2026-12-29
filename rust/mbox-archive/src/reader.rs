use crate::{import::Variant, HEADER_LIMIT, MESSAGE_LIMIT};
use regex::bytes::Regex;
use std::sync::OnceLock;

const LINE_LIMIT: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Line,
    Headers,
    Variant,
    Format,
    Ambiguous,
    Input,
    Cancelled,
}

impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Line => "mbox_line",
            Self::Headers => "mbox_headers",
            Self::Variant => "mbox_variant",
            Self::Format => "mbox_format",
            Self::Ambiguous => "mbox_ambiguous",
            Self::Input => "mbox_read",
            Self::Cancelled => "mbox_cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Oversized,
    MalformedHeaders,
}

impl Failure {
    pub fn message(self) -> &'static str {
        match self {
            Self::Oversized => {
                "Message exceeds the 32 MiB MBOX import limit; retained in the source snapshot."
            }
            Self::MalformedHeaders => {
                "Malformed or truncated message headers; retained in the source snapshot."
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub start: u64,
    pub end: u64,
    pub raw: Option<Vec<u8>>,
    pub failure: Option<Failure>,
}

fn text_line(bytes: &[u8]) -> &[u8] {
    bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(bytes)
}

pub fn is_envelope(bytes: &[u8]) -> bool {
    static ENVELOPE: OnceLock<Regex> = OnceLock::new();
    bytes.len() < 512
        && ENVELOPE
            .get_or_init(|| {
                Regex::new(concat!(
        r"(?-u:\AFrom [^ \t\n\r\x0b\x0c\xa0]+ (?:Mon|Tue|Wed|Thu|Fri|Sat|Sun) ",
        r"(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) [ 0-9][0-9] ",
        r"[0-9]{2}:[0-9]{2}:[0-9]{2}(?: [A-Za-z+0-9:-]+)? [0-9]{4}(?: [A-Za-z+0-9:-]+)?\z)"
    )).unwrap()
            })
            .is_match(text_line(bytes))
}

pub(crate) fn from_quote_depth(line: &[u8]) -> Option<usize> {
    let depth = line.iter().take_while(|&&byte| byte == b'>').count();
    line[depth..].starts_with(b"From ").then_some(depth)
}

struct Lines<I> {
    input: I,
    offset: u64,
    unterminated: bool,
}

impl<I, B> Lines<I>
where
    I: Iterator<Item = Result<B, Error>>,
    B: AsRef<[u8]>,
{
    fn next(&mut self) -> Result<Option<(u64, B)>, Error> {
        let Some(line) = self.input.next().transpose()? else {
            return Ok(None);
        };
        let bytes = line.as_ref();
        if bytes.len() > LINE_LIMIT {
            return Err(Error::Line);
        }
        let Some((&last, prefix)) = bytes.split_last() else {
            return Err(Error::Input);
        };
        if self.unterminated || prefix.contains(&b'\n') {
            return Err(Error::Input);
        }
        let start = self.offset;
        self.offset = start.checked_add(bytes.len() as u64).ok_or(Error::Input)?;
        self.unterminated = last != b'\n';
        Ok(Some((start, line)))
    }

    fn headers(&mut self, start: u64) -> Result<Message, Error> {
        let mut head = Vec::with_capacity(256);
        let mut field = false;
        let mut malformed = false;
        while let Some((_, line)) = self.next()? {
            let bytes = line.as_ref();
            if bytes.len() > HEADER_LIMIT - head.len() {
                return Err(Error::Headers);
            }
            head.extend_from_slice(bytes);
            let text = text_line(bytes);
            if text.is_empty() {
                return Ok(Message {
                    start,
                    raw: Some(head),
                    valid: field && !malformed,
                });
            }
            let name = text
                .iter()
                .position(|&byte| byte == b':')
                .map(|colon| &text[..colon]);
            if let Some(name) = name {
                let end = name
                    .iter()
                    .rposition(|b| !matches!(b, b' ' | 9..=13 | 0xa0));
                if end.is_some_and(|end| name[..=end].eq_ignore_ascii_case(b"Content-Length")) {
                    return Err(Error::Variant);
                }
                if !name.is_empty() && name.iter().all(|b| matches!(b, b'!'..=b'~')) {
                    field = true;
                    continue;
                }
            }
            malformed |= !field || !matches!(text[0], b' ' | b'\t');
        }
        Ok(Message {
            start,
            raw: Some(head),
            valid: false,
        })
    }
}

struct Message {
    start: u64,
    raw: Option<Vec<u8>>,
    valid: bool,
}

impl Message {
    fn append(&mut self, bytes: &[u8]) {
        if let Some(raw) = &mut self.raw {
            if bytes.len() <= MESSAGE_LIMIT - raw.len() {
                raw.extend_from_slice(bytes);
            } else {
                self.raw = None;
            }
        }
    }

    fn finish(self, end: u64) -> Entry {
        let failure = if self.raw.is_none() {
            Some(Failure::Oversized)
        } else if !self.valid {
            Some(Failure::MalformedHeaders)
        } else {
            None
        };
        Entry {
            start: self.start,
            end,
            raw: self.raw,
            failure,
        }
    }
}

fn next_entry<B: AsRef<[u8]>>(
    lines: &mut Lines<impl Iterator<Item = Result<B, Error>>>,
    following: &mut Option<Message>,
    variant: Variant,
) -> Result<Option<Entry>, Error> {
    let mut message = if let Some(message) = following.take() {
        message
    } else {
        let Some((start, line)) = lines.next()? else {
            return Ok(None);
        };
        if !is_envelope(line.as_ref()) {
            return Err(Error::Format);
        }
        lines.headers(start)?
    };
    while let Some((start, line)) = lines.next()? {
        let bytes = line.as_ref();
        if is_envelope(bytes) {
            let header = lines.headers(start)?;
            if !header.valid {
                return Err(Error::Ambiguous);
            }
            *following = Some(header);
            return Ok(Some(message.finish(start)));
        }
        let unquote = from_quote_depth(bytes)
            .is_some_and(|depth| depth == 1 || depth > 0 && variant == Variant::Mboxrd);
        message.append(&bytes[usize::from(unquote)..]);
    }
    Ok(Some(message.finish(lines.offset)))
}

/// Supply physical lines from the scanner at the verified start offset, with original
/// LF/CRLF bytes and an optional final unterminated line. An error terminates the iterator.
pub fn entries<B: AsRef<[u8]>>(
    input: impl Iterator<Item = Result<B, Error>>,
    offset: u64,
    variant: Variant,
) -> impl Iterator<Item = Result<Entry, Error>> {
    let mut lines = Lines {
        input: input.fuse(),
        offset,
        unterminated: false,
    };
    let mut following = None;
    let mut stopped = false;
    std::iter::from_fn(move || {
        if stopped {
            return None;
        }
        let entry = next_entry(&mut lines, &mut following, variant);
        stopped = !matches!(entry, Ok(Some(_)));
        entry.transpose()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_scanner_boundary_stops_without_an_entry() {
        let lines = [
            Ok(b"From - Thu Jan  1 00:00:00 1970\n".as_slice()),
            Ok(b"Subject: fixture\n\n"),
        ];
        let mut reader = entries(lines.into_iter(), 0, Variant::Mboxrd);
        assert_eq!(reader.next(), Some(Err(Error::Input)));
        assert_eq!(reader.next(), None);
    }
}
