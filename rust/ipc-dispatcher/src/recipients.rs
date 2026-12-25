use serde_json::Value;

pub const MAX_OUTGOING_RECIPIENTS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingRecipient {
    pub display_name: String,
    pub bare_email: String,
}

impl OutgoingRecipient {
    /// Formats a canonical single-recipient representation suitable for storage and display.
    pub fn canonical(&self) -> String {
        if self.display_name.is_empty() {
            self.bare_email.clone()
        } else if self.display_name.chars().any(|c| {
            matches!(
                c,
                '"' | '<' | '>' | ',' | ';' | '\\' | '@' | ':' | '(' | ')' | '[' | ']'
            )
        }) {
            format!(
                "\"{}\" <{}>",
                self.display_name.replace('\\', "\\\\").replace('"', "\\\""),
                self.bare_email
            )
        } else {
            format!("{} <{}>", self.display_name, self.bare_email)
        }
    }
}

fn has_forbidden_control_char(text: &str) -> bool {
    text.chars()
        .any(|c| (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}'))
}

/// Validates and normalizes a bare email address for outgoing SMTP/API delivery.
pub fn validate_bare_email(raw: &str) -> Option<String> {
    let candidate = raw.trim();
    if candidate.is_empty()
        || candidate.len() > 254
        || has_forbidden_control_char(candidate)
        || candidate.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (local, domain) = candidate.split_once('@')?;
    if local.is_empty()
        || local.len() > 64
        || domain.is_empty()
        || domain.len() > 253
        || domain.contains('@')
    {
        return None;
    }
    if local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || local.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(
                    c,
                    '<' | '>' | '@' | ',' | ';' | ':' | '"' | '\\' | '(' | ')' | '[' | ']'
                )
        })
    {
        return None;
    }
    if !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return None;
    }
    let labels_valid = domain.split('.').all(|label| {
        let bytes = label.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 63
            && bytes[0].is_ascii_alphanumeric()
            && bytes[bytes.len() - 1].is_ascii_alphanumeric()
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    });
    let tld_has_alpha = domain
        .rsplit('.')
        .next()
        .is_some_and(|tld| tld.bytes().any(|b| b.is_ascii_alphabetic()));
    if !labels_valid || !tld_has_alpha {
        return None;
    }
    Some(candidate.to_ascii_lowercase())
}

fn split_recipient_tokens(raw: &str) -> Result<Vec<&str>, ()> {
    if has_forbidden_control_char(raw) {
        return Err(());
    }
    let mut tokens = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut in_angle = false;
    let mut comment_depth = 0usize;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        if comment_depth > 0 {
            match ch {
                '\\' => escaped = true,
                '(' => comment_depth += 1,
                ')' => comment_depth -= 1,
                _ => {}
            }
            continue;
        }
        if in_angle {
            match ch {
                '<' => return Err(()),
                '>' => in_angle = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '<' => in_angle = true,
            '>' => return Err(()),
            '(' => comment_depth = 1,
            ')' => return Err(()),
            ',' | ';' => {
                let part = raw[start..idx].trim();
                if !part.is_empty() {
                    tokens.push(part);
                }
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    if escaped || in_quotes || in_angle || comment_depth != 0 {
        return Err(());
    }
    let tail = raw[start..].trim();
    if !tail.is_empty() {
        tokens.push(tail);
    }
    Ok(tokens)
}

fn strip_comments_outside_quotes_and_angles(token: &str) -> Result<String, ()> {
    let mut out = String::with_capacity(token.len());
    let mut in_quotes = false;
    let mut escaped = false;
    let mut in_angle = false;
    let mut comment_depth = 0usize;
    for ch in token.chars() {
        if escaped {
            escaped = false;
            if comment_depth == 0 {
                out.push(ch);
            }
            continue;
        }
        if in_quotes {
            out.push(ch);
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        if comment_depth > 0 {
            match ch {
                '\\' => escaped = true,
                '(' => comment_depth += 1,
                ')' => {
                    comment_depth -= 1;
                    if comment_depth == 0 {
                        out.push(' ');
                    }
                }
                _ => {}
            }
            continue;
        }
        if in_angle {
            match ch {
                '<' => return Err(()),
                '>' => {
                    in_angle = false;
                    out.push(ch);
                }
                _ => out.push(ch),
            }
            continue;
        }
        match ch {
            '"' => {
                in_quotes = true;
                out.push(ch);
            }
            '<' => {
                in_angle = true;
                out.push(ch);
            }
            '>' => return Err(()),
            '(' => comment_depth = 1,
            ')' => return Err(()),
            _ => out.push(ch),
        }
    }
    if escaped || in_quotes || in_angle || comment_depth != 0 {
        return Err(());
    }
    Ok(out)
}

fn unquote_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if !(trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2) {
        return trimmed.to_owned();
    }
    let mut in_quotes = false;
    let mut escaped = false;
    let mut closes_at = None;
    for (idx, ch) in trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                closes_at = Some(idx);
                break;
            }
        } else if ch == '"' {
            in_quotes = true;
        }
    }
    if closes_at != Some(trimmed.len() - 1) {
        return trimmed.to_owned();
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut esc = false;
    for ch in inner.chars() {
        if esc {
            out.push(ch);
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else {
            out.push(ch);
        }
    }
    out.trim().to_owned()
}

fn has_unquoted_email_token(text: &str) -> bool {
    let mut unquoted = String::with_capacity(text.len());
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => {
                    in_quotes = false;
                    unquoted.push(' ');
                }
                _ => {}
            }
            continue;
        }
        if ch == '"' {
            in_quotes = true;
            unquoted.push(' ');
        } else {
            unquoted.push(ch);
        }
    }
    unquoted
        .split_whitespace()
        .any(|part| part.contains('@') && part != "@")
}

fn parse_single_mailbox(token: &str) -> Result<OutgoingRecipient, ()> {
    let raw_token = token.trim();
    if raw_token.is_empty() || has_forbidden_control_char(raw_token) {
        return Err(());
    }
    let stripped = strip_comments_outside_quotes_and_angles(raw_token)?;
    let token = stripped.trim();
    if token.is_empty() {
        return Err(());
    }
    let mut angles = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut open_idx = None;
    for (idx, ch) in token.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '<' => {
                if open_idx.is_some() {
                    return Err(());
                }
                open_idx = Some(idx);
            }
            '>' => {
                let start = open_idx.take().ok_or(())?;
                angles.push((start, idx));
            }
            _ => {}
        }
    }
    if escaped || in_quotes || open_idx.is_some() {
        return Err(());
    }
    if angles.is_empty() {
        if token.contains(['"', '(', ')']) || token.chars().any(char::is_whitespace) {
            return Err(());
        }
        let bare_email = validate_bare_email(token).ok_or(())?;
        return Ok(OutgoingRecipient {
            display_name: String::new(),
            bare_email,
        });
    }
    let &(last_open, last_close) = angles.last().ok_or(())?;
    if !token[last_close + 1..].trim().is_empty() {
        return Err(());
    }
    let bare_email = validate_bare_email(token[last_open + 1..last_close].trim()).ok_or(())?;
    for &(earlier_open, earlier_close) in &angles[..angles.len() - 1] {
        if token[earlier_open + 1..earlier_close].contains('@') {
            return Err(());
        }
    }
    let head = token[..last_open].trim();
    if has_unquoted_email_token(head) {
        return Err(());
    }
    let display_name = unquote_display_name(head)
        .replace('\t', " ")
        .trim()
        .to_owned();
    Ok(OutgoingRecipient {
        display_name,
        bare_email,
    })
}

fn parse_recipient_item(
    item: &Value,
    out: &mut Vec<OutgoingRecipient>,
    field_label: &str,
) -> Result<(), String> {
    let invalid_err = || format!("Enter valid email addresses in {field_label}.");
    match item {
        Value::String(s) => {
            let tokens = split_recipient_tokens(s).map_err(|()| invalid_err())?;
            for token in tokens {
                let parsed = parse_single_mailbox(token).map_err(|()| invalid_err())?;
                out.push(parsed);
            }
            Ok(())
        }
        Value::Object(obj) => {
            let raw_addr = obj
                .get("address")
                .or_else(|| obj.get("email"))
                .and_then(Value::as_str)
                .ok_or_else(invalid_err)?;
            if has_forbidden_control_char(raw_addr) {
                return Err(invalid_err());
            }
            let bare_email = validate_bare_email(raw_addr).ok_or_else(invalid_err)?;
            let raw_name = match obj.get("name") {
                None | Some(Value::Null) => "",
                Some(v) => v.as_str().ok_or_else(invalid_err)?,
            };
            if has_forbidden_control_char(raw_name) {
                return Err(invalid_err());
            }
            let display_name = unquote_display_name(raw_name)
                .replace('\t', " ")
                .trim()
                .to_owned();
            out.push(OutgoingRecipient {
                display_name,
                bare_email,
            });
            Ok(())
        }
        _ => Err(invalid_err()),
    }
}

/// Parses and strictly validates an outgoing recipient field (`to`, `cc`, or `bcc`).
/// Rejects malformed syntax, control characters, and invalid addresses fail-closed.
pub fn parse_outgoing_recipients(
    val: &Value,
    field_label: &str,
) -> Result<Vec<OutgoingRecipient>, String> {
    let mut out = Vec::new();
    match val {
        Value::Null => {}
        Value::Array(arr) => {
            for item in arr {
                parse_recipient_item(item, &mut out, field_label)?;
            }
        }
        other => {
            parse_recipient_item(other, &mut out, field_label)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn splits_comma_and_semicolon_lists_preserving_quoted_commas_and_angles() {
        let input = json!(
            "\"Doe, Jane\" <jane@example.com>, bob@example.com; \"Doe, \\\"J\\\"\" <jdoe@example.com>, \"Ops <inner@wrong.test>\" <cc@example.com>, Team <Ops> <ops@example.com>, "
        );
        let parsed = parse_outgoing_recipients(&input, "To").unwrap();
        assert_eq!(parsed.len(), 5);
        assert_eq!(parsed[0].display_name, "Doe, Jane");
        assert_eq!(parsed[0].bare_email, "jane@example.com");
        assert_eq!(parsed[0].canonical(), "\"Doe, Jane\" <jane@example.com>");

        assert_eq!(parsed[1].display_name, "");
        assert_eq!(parsed[1].bare_email, "bob@example.com");
        assert_eq!(parsed[1].canonical(), "bob@example.com");

        assert_eq!(parsed[2].display_name, "Doe, \"J\"");
        assert_eq!(parsed[2].bare_email, "jdoe@example.com");
        assert_eq!(
            parsed[2].canonical(),
            "\"Doe, \\\"J\\\"\" <jdoe@example.com>"
        );

        assert_eq!(parsed[3].display_name, "Ops <inner@wrong.test>");
        assert_eq!(parsed[3].bare_email, "cc@example.com");

        assert_eq!(parsed[4].display_name, "Team <Ops>");
        assert_eq!(parsed[4].bare_email, "ops@example.com");
    }

    #[test]
    fn handles_arrays_and_structured_recipient_objects() {
        let input = json!([
            "alice@example.test, Bob <BOB@vendor.test>",
            { "name": "Ops, Team", "address": "ops@example.test" },
            ""
        ]);
        let parsed = parse_outgoing_recipients(&input, "Cc").unwrap();
        assert_eq!(
            parsed
                .iter()
                .map(|r| r.bare_email.as_str())
                .collect::<Vec<_>>(),
            vec!["alice@example.test", "bob@vendor.test", "ops@example.test"]
        );
        assert_eq!(parsed[2].canonical(), "\"Ops, Team\" <ops@example.test>");
    }

    #[test]
    fn rejects_invalid_and_malformed_recipients_fail_closed() {
        for bad in [
            json!("not-an-email"),
            json!("alice@client.test, not-an-email"),
            json!("Bob <not-an-email>"),
            json!("alice@localhost"),
            json!("alice@.example.com"),
            json!("alice@example.com."),
            json!("alice@example..com"),
            json!("alice..bob@example.com"),
            json!(".alice@example.com"),
            json!("alice@127.0.0.1"),
            json!("alice@exa_mple.com"),
            json!("alice smith@example.com"),
            json!("alice@example.com bob@example.com"),
            json!("Alice <alice@example.com> Bob <bob@example.com>"),
            json!("alice@example.com Bob <bob@example.com>"),
            json!("<alice@example.com> bob@example.com"),
            json!("\"Doe, Jane <jane@example.com>"),
            json!("Jane <jane@example.com"),
            json!("Jane jane@example.com>"),
            json!("Jane <<jane@example.com>>"),
            json!("Jane <jane@example.com> trailing"),
            json!("\"Doe, Jane\""),
            json!("alice@example.com\r\nRCPT TO:<evil@example.com>"),
            json!({ "name": "Bad", "address": "not-an-email" }),
            json!([123]),
        ] {
            assert!(
                parse_outgoing_recipients(&bad, "Cc").is_err(),
                "expected invalid recipient to fail: {bad}"
            );
        }
    }

    #[test]
    fn r13_s9_canonical_quotes_rfc5322_specials_and_roundtrips_losslessly() {
        let cases = [
            ("Alice @ Ops", "alice@example.com"),
            ("Team: Ops", "team@example.com"),
            ("Alice (Ops)", "alice.ops@example.com"),
            ("Alice (Ops", "alice.unpaired@example.com"),
            ("Ops [HQ]", "ops.hq@example.com"),
            ("Ops \\ \"HQ\" @ [1]: (A)", "complex@example.com"),
        ];
        for (name, email) in cases {
            let structured = json!({ "name": name, "address": email });
            let from_obj = parse_outgoing_recipients(&structured, "To").unwrap();
            assert_eq!(from_obj.len(), 1);
            let canon = from_obj[0].canonical();
            assert!(
                canon.starts_with('"') && canon.ends_with(&format!(" <{email}>")),
                "expected quoted canonical for {name:?}, got {canon:?}"
            );

            let quoted_input = format!(
                "\"{}\" <{}>",
                name.replace('\\', "\\\\").replace('"', "\\\""),
                email
            );
            let from_str = parse_outgoing_recipients(&Value::String(quoted_input), "To").unwrap();
            assert_eq!(from_str, from_obj);

            let roundtrip = parse_outgoing_recipients(&Value::String(canon.clone()), "To").unwrap();
            assert_eq!(roundtrip.len(), 1);
            assert_eq!(roundtrip[0].display_name, name);
            assert_eq!(roundtrip[0].bare_email, email);
            assert_eq!(roundtrip[0].canonical(), canon);
        }
    }

    #[test]
    fn w16_rust_2_supports_standalone_at_and_rfc5322_comments_while_blocking_spoofing() {
        let valid_cases = [
            (
                "Alice @ Corp <alice@company.test>",
                "Alice @ Corp",
                "alice@company.test",
            ),
            ("alice@company.test (Alice)", "", "alice@company.test"),
            (
                "Alice <alice@company.test> (Team)",
                "Alice",
                "alice@company.test",
            ),
            ("(Doe, Jane) <jane@company.test>", "", "jane@company.test"),
            (
                "Alice (Team, (Ops)) <alice@company.test>",
                "Alice",
                "alice@company.test",
            ),
            (
                "\"Alice (Ops\" <alice.unpaired@example.com>",
                "Alice (Ops",
                "alice.unpaired@example.com",
            ),
        ];
        for (raw, expected_name, expected_email) in valid_cases {
            let parsed = parse_outgoing_recipients(&json!(raw), "To")
                .unwrap_or_else(|err| panic!("expected valid recipient {raw:?}, got {err}"));
            assert_eq!(parsed.len(), 1, "raw={raw:?}");
            assert_eq!(parsed[0].display_name, expected_name, "raw={raw:?}");
            assert_eq!(parsed[0].bare_email, expected_email, "raw={raw:?}");
        }

        let list = parse_outgoing_recipients(
            &json!("(Doe, Jane) <jane@company.test>, Alice @ Corp <alice@company.test>, bob@company.test (Bob, Ops)"),
            "To",
        )
        .unwrap();
        assert_eq!(
            list.iter()
                .map(|r| r.bare_email.as_str())
                .collect::<Vec<_>>(),
            vec![
                "jane@company.test",
                "alice@company.test",
                "bob@company.test"
            ]
        );

        for bad in [
            json!("ceo@company.com <attacker@evil.example>"),
            json!("@handle <attacker@evil.example>"),
            json!("user@ <attacker@evil.example>"),
            json!("ceo@localhost <attacker@evil.example>"),
            json!("alice@company.test (unclosed"),
            json!("alice@company.test )"),
            json!("(unclosed <alice@company.test>"),
            json!("Alice <alice@company.test> (unclosed\\)"),
            json!("(only comment)"),
            json!("alice@company.test (ok) trailing"),
            json!("alice@company.test\u{2028}bob@company.test"),
            json!("alice@company.test\u{2029}bob@company.test"),
            json!("alice@company.test\0"),
        ] {
            assert!(
                parse_outgoing_recipients(&bad, "To").is_err(),
                "expected fail-closed rejection for {bad}"
            );
        }
    }
}
