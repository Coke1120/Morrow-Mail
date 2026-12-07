//! Mailparser supplies decoded Reply-To groups. Nodemailer's addressparser
//! supplies sender and fallback To rows; this module validates those rows.
use crate::{address, addresses, string, trim, SPACE};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

pub fn bare_address(input: &str) -> String {
    let parsed = address(input);
    if trim(input).to_lowercase() == parsed {
        parsed
    } else {
        String::new()
    }
}

pub fn header_parts(value: &str, parsed: &[Value]) -> (String, String) {
    let direct = bare_address(value);
    if !direct.is_empty() {
        return (direct, String::new());
    }
    let mut valid = parsed.iter().filter_map(|row| {
        let email = bare_address(string(&row["address"]));
        (!email.is_empty()).then(|| (email, string(&row["name"]).to_owned()))
    });
    match (valid.next(), valid.next()) {
        (Some(parts), None) => parts,
        _ => (String::new(), String::new()),
    }
}

pub fn saved_address(row: &Value, parsed: &[Value]) -> String {
    let separate = bare_address(string(&row["from_address"]));
    if separate.is_empty() {
        header_parts(string(&row["from_addr"]), parsed).0
    } else {
        separate
    }
}

pub fn cached_name_matches(row: &Value, parsed: &[Value]) -> bool {
    let Some(name) = row["from_display_name"].as_str() else {
        return false;
    };
    let address = bare_address(string(&row["from_address"]));
    let raw = string(&row["from_addr"]);
    if !address.is_empty()
        && raw
            .strip_prefix(name)
            .is_some_and(|tail| tail.to_lowercase() == format!(" <{address}>"))
    {
        return true;
    }
    let (parsed_address, parsed_name) = header_parts(raw, parsed);
    parsed_name == name && (address.is_empty() || parsed_address == address)
}

pub fn reply_to(input: &Value) -> Vec<Value> {
    fn collect(input: &Value, result: &mut Vec<Value>) {
        let rows = input.as_array().or_else(|| input["value"].as_array());
        for row in rows.into_iter().flatten() {
            if result.len() == 100 {
                return;
            }
            if crate::truthy(&row["group"]) {
                collect(&row["group"], result);
            } else if let Some(email) = addresses(&row["address"]).into_iter().next() {
                let name =
                    string(&row["name"]).replace(|ch: char| ch <= '\u{1f}' || ch == '\x7f', " ");
                result.push(json!({ "address": email, "name": trim(&name) }));
            }
        }
    }
    let mut result = Vec::new();
    collect(input, &mut result);
    result
}

static HEADER_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r?\n\r?\n").unwrap());
static FOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r?\n[ \t]+").unwrap());
static FOR_RECIPIENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i-u:\bfor){SPACE}+(<[^<>]+>|[^{space};]+){SPACE}*;",
        space = &SPACE[1..SPACE.len() - 1]
    ))
    .unwrap()
});
static MANUAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^no(?:{SPACE}*;|$)")).unwrap());
static AUTO_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
    r"^(?:multipart/report|message/(?:delivery-status|disposition-notification)|text/vnd\.google\.email-reaction\+json)(?:{SPACE}*;|$)"
)).unwrap()
});
static MESSAGE_ID: LazyLock<Regex> = LazyLock::new(|| {
    let atom = r"[A-Za-z0-9!#$%&'*+/=?^_`{|}~-]+";
    Regex::new(&format!(r"^<{atom}(?:\.{atom})*@{atom}(?:\.{atom})*>$")).unwrap()
});

fn field(line: &str) -> Option<(String, &str)> {
    line.split_once(':')
        .map(|(key, value)| (key.to_lowercase(), trim(value)))
}

fn response_evidence(
    fields: &[Option<(String, &str)>],
    received: &Value,
    parse: impl FnOnce(&str) -> Vec<Value>,
) -> Option<Value> {
    let mut senders = Vec::new();
    let mut parents = Vec::new();
    for field in fields {
        let (name, value) = field.as_ref()?;
        if name.is_empty() {
            return None;
        }
        match name.as_str() {
            "from" => senders.push(*value),
            "in-reply-to" => parents.push(*value),
            "auto-submitted" if !MANUAL.is_match(&value.to_lowercase()) => {
                return Some(json!({ "kind": "automatic" }))
            }
            "x-autoreply" | "x-autorespond" | "x-auto-reply" | "x-autoresponse" => {
                return Some(json!({ "kind": "automatic" }))
            }
            "precedence"
                if value.eq_ignore_ascii_case("auto_reply")
                    || value.eq_ignore_ascii_case("auto-reply") =>
            {
                return Some(json!({ "kind": "automatic" }))
            }
            "return-path" if *value == "<>" => return Some(json!({ "kind": "automatic" })),
            "content-type" if AUTO_TYPE.is_match(&value.to_lowercase()) => {
                return Some(json!({ "kind": "automatic" }))
            }
            _ => {}
        }
    }
    let ([sender], [parent]) = (senders.as_slice(), parents.as_slice()) else {
        return None;
    };
    if sender.contains(['\r', '\n', '\0']) {
        return None;
    }
    let parsed = parse(sender);
    let [row] = parsed.as_slice() else {
        return None;
    };
    let from = address(string(&row["address"]));
    let parent = if parent.starts_with('<') {
        (*parent).to_owned()
    } else {
        format!("<{parent}>")
    };
    (parent.len() <= 998 && MESSAGE_ID.is_match(&parent) && !from.is_empty()).then(|| {
        json!({
            "kind": "ordinary", "from": from, "parent": parent, "receivedAt": received
        })
    })
}

/// Inspect delivery headers from the outer message and enrich them with
/// Mailparser's decoded Reply-To. The callback parses a single follow-up From.
pub fn recipient_headers(
    raw: &str,
    reply: &Value,
    received: &Value,
    parse_from: impl FnOnce(&str) -> Vec<Value>,
) -> Value {
    let end = HEADER_END.find(raw).map(|found| found.start());
    let head = FOLD.replace_all(&raw[..end.unwrap_or(raw.len())], " ");
    let fields: Vec<_> = head
        .split('\n')
        .map(|line| field(line.strip_suffix('\r').unwrap_or(line)))
        .collect();
    let mut original = Vec::new();
    let mut delivered = Vec::new();
    let mut envelope = Vec::new();
    for (key, value) in fields.iter().flatten() {
        match key.as_str() {
            "x-original-to" => original.extend(addresses(&json!(value))),
            "delivered-to" => delivered.extend(addresses(&json!(value))),
            "envelope-to" | "x-envelope-to" => envelope.extend(addresses(&json!(value))),
            "received" => {
                if let Some(matched) = FOR_RECIPIENT.captures(value) {
                    envelope.extend(addresses(&json!(&matched[1])));
                }
            }
            _ => {}
        }
    }
    fn capped(items: Vec<String>) -> Vec<String> {
        let mut seen = HashSet::new();
        items
            .into_iter()
            .filter(|email| seen.insert(email.clone()))
            .take(100)
            .collect()
    }
    let mut result = json!({ "originalTo": capped(original), "deliveredTo": capped(delivered),
        "envelopeTo": capped(envelope), "replyTo": reply_to(reply) });
    if end.is_some_and(|end| end > 0) && head.len() <= 64 * 1024 {
        if let Some(evidence) = response_evidence(&fields, received, parse_from) {
            result["followupReply"] = evidence;
        }
    }
    result
}

/// Compare the independent saved To field. The callback is used only for
/// legacy text where direct and terminal mailbox checks cannot decide.
pub fn to_me(to_json: &str, account: &str, mut parse: impl FnMut(&str) -> Vec<Value>) -> bool {
    let owner = bare_address(account);
    if owner.is_empty() {
        return false;
    }
    let Ok(Value::Array(recipients)) = serde_json::from_str::<Value>(to_json) else {
        return false;
    };
    recipients.iter().any(|item| {
        let Some(text) = item.as_str() else {
            return bare_address(string(&item["address"])) == owner;
        };
        let direct = bare_address(text);
        if !direct.is_empty() {
            return direct == owner;
        }
        if let Some(value) = trim(text)
            .strip_suffix('>')
            .and_then(|s| s.rsplit_once('<').map(|(_, address)| address))
            .filter(|part| !part.is_empty() && !part.contains('>'))
        {
            return bare_address(value) == owner;
        }
        !text.contains(['<', '>'])
            && parse(text)
                .iter()
                .any(|row| bare_address(string(&row["address"])) == owner)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_to_and_ambiguous_sender() {
        let rows = [
            json!({ "address": "one@x.test" }),
            json!({ "address": "two@x.test" }),
        ];
        assert_eq!(header_parts("one@x.test, two@x.test", &rows).0, "");
        assert!(!to_me(
            r#"["Name <one@x.test> <two@x.test>"]"#,
            "one@x.test",
            |_| { panic!("terminal address rules out a match") }
        ));
        assert!(to_me(
            r#"["Name <one@x.test> <two@x.test>"]"#,
            "two@x.test",
            |_| { panic!("terminal address already matched") }
        ));
    }

    #[test]
    fn only_complete_outer_headers_prove_an_ordinary_reply() {
        let head = "From: From <sender@x.test>\r\nIn-Reply-To: <parent_id@x.test>\r\n";
        let reply = recipient_headers(
            &format!("{head}\r\nDelivered-To: body@x.test"),
            &Value::Null,
            &json!(42),
            |from| {
                assert_eq!(from, "From <sender@x.test>");
                vec![json!({ "address": "sender@x.test" })]
            },
        );
        assert_eq!(reply["followupReply"]["parent"], "<parent_id@x.test>");
        assert_eq!(reply["deliveredTo"], json!([]));
        let partial = recipient_headers(head, &Value::Null, &Value::Null, |_| {
            panic!("partial header block")
        });
        assert!(partial.get("followupReply").is_none());
    }
}
