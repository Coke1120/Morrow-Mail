use crate::{address, headers::bare_address, rows, sender_preview, string, trim};
use serde_json::Value;

pub fn normalize(input: &str) -> String {
    trim(input).to_lowercase()
}

pub fn text(subject: &str, from: &str, snippet: &str) -> String {
    format!("{subject}\n{from}\n{snippet}").to_lowercase()
}

/// Subject and snippet are the display text after the host's repair decision.
pub fn connected_text(
    subject: &str,
    from: &str,
    snippet: &str,
    display_name: &str,
    address: &str,
) -> String {
    let sender = if address.is_empty() { from } else { address };
    let bare = bare_address(sender);
    let rendered_from = if !display_name.is_empty() && !bare.is_empty() {
        sender_preview(&bare, display_name)
    } else {
        from.to_owned()
    };
    text(subject, &rendered_from, snippet)
}

pub fn saved_to(input: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<Value>(input) else {
        return Vec::new();
    };
    rows(&value)
        .iter()
        .filter_map(|item| {
            if let Some(item) = item.as_str() {
                let item = trim(item);
                return (!item.is_empty()).then(|| item.to_owned());
            }
            let email = trim(string(&item["address"]));
            let email = if email.is_empty() {
                trim(string(&item["email"]))
            } else {
                email
            };
            if email.is_empty() {
                return None;
            }
            let name = trim(string(&item["name"]));
            let quoted;
            let label = if name.contains(['"', '<', '>', ',', ';']) {
                quoted = format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
                &quoted
            } else {
                name
            };
            Some(sender_preview(email, label))
        })
        .collect()
}

pub fn matches_draft_to(input: &str, literal: &str) -> bool {
    saved_to(input)
        .iter()
        .any(|value| normalize(value).contains(literal))
}

pub fn first_draft_to(input: &str) -> String {
    let first = saved_to(input).into_iter().next().unwrap_or_default();
    let mut quoted = false;
    let mut angle = false;
    let mut chars = first.char_indices();
    while let Some((at, ch)) = chars.next() {
        match ch {
            '\\' if quoted => {
                chars.next();
            }
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' | ';' if !quoted && !angle => {
                let candidate = trim(&first[..at]);
                if !address(candidate).is_empty() {
                    return candidate.to_owned();
                }
                break;
            }
            _ => {}
        }
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_to_preserves_literal_unicode_and_first_mailbox() {
        let saved = r#"["\"ΟΣ, %_\" <owner@x.test>, second@x.test", {"email":"alias@x.test","name":"東京; 夜"}]"#;
        assert_eq!(first_draft_to(saved), "\"ΟΣ, %_\" <owner@x.test>");
        assert!(matches_draft_to(saved, &normalize("ος, %_")));
        assert!(!matches_draft_to(saved, &normalize("ος, %x")));
        assert_eq!(saved_to(saved)[1], "\"東京; 夜\" <alias@x.test>");
    }
}
