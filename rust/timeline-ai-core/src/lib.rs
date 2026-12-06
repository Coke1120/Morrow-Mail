#![forbid(unsafe_code)]

//! Deterministic preprocessing for already captured mail and AI operation metadata.

pub mod ipc;

mod summary;
mod timeline;

pub use summary::{
    message_input, summary_input, validate_summary, Headers, Mail, Message, Summary, SummaryInput,
};
pub use timeline::{
    case_evidence, date_evidence, event_period, merge_parts, sort_events, split_text, Candidate,
    CaseContent, CaseEvidence, DateEvidence, Event, MergedParts, SourceDate,
};

/// Explicit, request-local counterpart of the host's async operation context.
/// Consumers still have to acquire and recheck the host's consent lease.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AiContext<'a> {
    stamp: Option<&'a str>,
    background: bool,
}

impl<'a> AiContext<'a> {
    pub fn operation(&self, current_stamp: impl FnOnce() -> Option<&'a str>) -> Self {
        Self {
            stamp: self
                .stamp
                .filter(|stamp| !stamp.is_empty())
                .or_else(current_stamp),
            background: self.background,
        }
    }

    pub fn background(&self) -> Self {
        Self {
            background: true,
            ..self.clone()
        }
    }

    pub fn stamp(&self) -> Option<&'a str> {
        self.stamp
    }

    pub fn is_background(&self) -> bool {
        self.background
    }

    /// Resolve the consent inputs the same way as the Node request boundary.
    pub fn request(&self, stamp: Option<&'a str>, background: bool) -> Self {
        Self {
            stamp: stamp.or(self.stamp),
            background: background || self.background,
        }
    }
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|ch: char| {
        matches!(ch, '\u{0009}'..='\u{000D}' | ' ' | '\u{00A0}' | '\u{1680}'
            | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}'
            | '\u{205F}' | '\u{3000}' | '\u{FEFF}')
    })
}

fn json_size(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value)
        .expect("core serializes only JSON-compatible data")
        .len()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_and_stamp_are_local_to_the_operation() {
        let root = AiContext::default();
        let foreground = root.operation(|| Some("one"));
        let child = foreground
            .background()
            .operation(|| panic!("already captured"));
        assert_eq!(child.stamp(), Some("one"));
        assert!(child.is_background());
        assert!(!foreground.is_background());
        assert_eq!(root.stamp(), None);
        assert_eq!(root.operation(|| Some("two")).stamp(), Some("two"));
    }

    #[test]
    fn timeline_never_splits_a_scalar_or_drops_text() {
        let text = "A🌔𠮷\\\n\"字";
        let parts = split_text(text, 7).unwrap();
        assert_eq!(parts.concat(), text);
        assert!(parts.iter().all(|part| json_size(part) <= 7));
        assert_eq!(split_text("🌔", 5), Err("request-bytes"));
    }

    #[test]
    fn summary_review_tracks_unavailable_full_body() {
        let body = "🌔".repeat(32_001);
        let mail = Mail {
            from: None,
            subject: None,
            date: None,
            text_body: Some(&body),
            plain_html_body: None,
            body_complete: Some(false),
            body_warning: None,
        };
        let input = summary_input(&mail).unwrap();
        assert_eq!(input.total_characters, 32_001);
        assert_eq!(input.excerpt.chars().count(), input.excerpt_characters);
        assert!(input.needs_review && input.parts.is_empty() && !input.warnings.is_empty());
        assert!(
            json_size(&message_input(
                &input.headers,
                input.excerpt,
                &input.warnings,
                1,
                true
            )) <= 16_000
        );
    }
}
