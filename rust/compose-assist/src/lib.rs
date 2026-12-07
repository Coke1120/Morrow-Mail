#![forbid(unsafe_code)]

//! Pure policies for already captured compose and message inputs.
//! The host retains the renderer content, review state and provider access.

pub mod draft;
pub mod menu;
pub mod translate;

/// Provide the stored date and convert the HTML fallback to plain text.
/// The shared core clips a date header at Unicode scalar boundaries.
pub use morrow_timeline_ai_core::{
    message_input, summary_input, validate_summary, Headers, Mail, Summary, SummaryInput,
};

fn js_space(ch: char) -> bool {
    matches!(ch, '\u{0009}'..='\u{000D}' | ' ' | '\u{00A0}' | '\u{1680}'
        | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}'
        | '\u{205F}' | '\u{3000}' | '\u{FEFF}')
}

fn js_index(key: &str) -> Option<u32> {
    let index = key.parse::<u32>().ok()?;
    (index != u32::MAX && index.to_string() == key).then_some(index)
}
