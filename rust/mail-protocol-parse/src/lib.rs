#![forbid(unsafe_code)]

//! Pure parsers for mail protocol data. Callers own I/O and all decisions to
//! trust a message or perform a provider action.

pub mod dsn;
pub mod ipc;
pub mod list;
pub mod sieve;
pub mod unsubscribe;

const HEADER_LIMIT: usize = 64 * 1024;

fn horizontal(value: &str) -> &str {
    value.trim_matches([' ', '\t'])
}

fn js_whitespace(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|c| matches!(c, b'!'..=b'9' | b';'..=b'~'))
}

fn valid_domain(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

fn dot_atom(value: &str) -> bool {
    value.split('.').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^`{|}~_".contains(&c))
    })
}
