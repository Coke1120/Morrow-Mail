use crate::{rows, string, trim, SPACE};
use regex::Regex;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

fn last_angled(text: &str) -> Option<&str> {
    let mut last = None;
    let mut angle_start: Option<usize> = None;
    let mut unclosed_quote_from: Option<usize> = None;
    let mut unclosed_comment_from: Option<usize> = None;
    let mut chars = text.char_indices();
    while let Some((i, ch)) = chars.next() {
        if ch == '"' && angle_start.is_none() && unclosed_quote_from.is_none_or(|pos| i < pos) {
            let mut snapshot = chars.clone();
            let mut closed = false;
            while let Some((_, qch)) = snapshot.next() {
                if qch == '\\' {
                    snapshot.next();
                    continue;
                }
                if qch == '"' {
                    closed = true;
                    break;
                }
            }
            if closed {
                chars = snapshot;
                continue;
            }
            unclosed_quote_from = Some(i);
        }
        if ch == '(' && angle_start.is_none() && unclosed_comment_from.is_none_or(|pos| i < pos) {
            let mut snapshot = chars.clone();
            let mut depth = 1usize;
            while let Some((_, cch)) = snapshot.next() {
                if cch == '\\' {
                    snapshot.next();
                    continue;
                }
                if cch == '(' {
                    depth += 1;
                } else if cch == ')' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            if depth == 0 {
                chars = snapshot;
                continue;
            }
            unclosed_comment_from = Some(i);
        }
        match ch {
            '<' => angle_start = Some(i + 1),
            '>' => {
                if let Some(start) = angle_start.take().filter(|&start| start < i) {
                    last = Some(&text[start..i]);
                }
            }
            _ => {}
        }
    }
    last
}

fn split_address_list(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut angle_depth = 0usize;
    let mut piece_has_at = false;
    let mut unclosed_quote_from: Option<usize> = None;
    let mut unclosed_comment_from: Option<usize> = None;
    let mut chars = text.char_indices();
    while let Some((i, ch)) = chars.next() {
        if ch == '"' && angle_depth == 0 && unclosed_quote_from.is_none_or(|pos| i < pos) {
            let mut snapshot = chars.clone();
            let mut closed = false;
            while let Some((_, qch)) = snapshot.next() {
                if qch == '\\' {
                    snapshot.next();
                    continue;
                }
                if qch == '"' {
                    closed = true;
                    break;
                }
            }
            if closed {
                chars = snapshot;
                continue;
            }
            unclosed_quote_from = Some(i);
        }
        if ch == '(' && angle_depth == 0 && unclosed_comment_from.is_none_or(|pos| i < pos) {
            let mut snapshot = chars.clone();
            let mut depth = 1usize;
            while let Some((_, cch)) = snapshot.next() {
                if cch == '\\' {
                    snapshot.next();
                    continue;
                }
                if cch == '(' {
                    depth += 1;
                } else if cch == ')' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            if depth == 0 {
                chars = snapshot;
                continue;
            }
            unclosed_comment_from = Some(i);
        }
        match ch {
            '<' => angle_depth += 1,
            '>' => angle_depth = angle_depth.saturating_sub(1),
            '@' => piece_has_at = true,
            ',' if angle_depth == 0 && piece_has_at => {
                let piece = trim(&text[start..i]);
                if !piece.is_empty() {
                    parts.push(piece);
                }
                start = i + ch.len_utf8();
                piece_has_at = false;
            }
            _ => {}
        }
    }
    let tail = trim(&text[start..]);
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn fold_header_breaks(text: &str) -> Cow<'_, str> {
    if !text.contains(['\r', '\n', '\0']) {
        return Cow::Borrowed(text);
    }
    let cleaned: Cow<'_, str> = if text.contains('\0') {
        Cow::Owned(text.replace('\0', ""))
    } else {
        Cow::Borrowed(text)
    };
    let mut out = String::with_capacity(cleaned.len());
    let mut chars = cleaned.chars().peekable();
    while let Some(ch) = chars.next() {
        if matches!(ch, ' ' | '\t') {
            let start_len = out.len();
            out.push(ch);
            while let Some(&next) = chars.peek() {
                if matches!(next, ' ' | '\t') {
                    out.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            if matches!(chars.peek(), Some('\r' | '\n')) {
                out.truncate(start_len);
                while matches!(chars.peek(), Some('\r' | '\n' | ' ' | '\t')) {
                    chars.next();
                }
                out.push(' ');
            }
        } else if matches!(ch, '\r' | '\n') {
            while matches!(chars.peek(), Some('\r' | '\n' | ' ' | '\t')) {
                chars.next();
            }
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(trim(&out).to_owned())
}

fn address_rows(value: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for item in rows(value) {
        let structured = string(&item["address"]);
        if structured.is_empty() {
            for part in split_address_list(trim(string(item))) {
                let stripped;
                let address = match last_angled(part) {
                    Some(a) => a,
                    None => {
                        stripped = crate::strip_comments(part);
                        &stripped
                    }
                };
                if address.contains(['\r', '\n', '\0']) || part.contains('\0') {
                    continue;
                }
                let clean_part = fold_header_breaks(part);
                let key = trim(address).to_lowercase();
                if key.contains('@') {
                    out.push((key, clean_part.into_owned()));
                }
            }
        } else {
            if structured.contains(['\r', '\n', '\0']) {
                continue;
            }
            let text = match item["name"].as_str() {
                Some(raw_name) => {
                    let clean_name = crate::sanitize_inline_header(raw_name);
                    if clean_name.is_empty() {
                        structured.to_owned()
                    } else if let Ok(quoted) = serde_json::to_string(clean_name.as_ref()) {
                        format!("{quoted} <{structured}>")
                    } else {
                        structured.to_owned()
                    }
                }
                None => structured.to_owned(),
            };
            // Renderer reply recipients use the original label and a looser key
            // than the sender authorization policy.
            let key = trim(structured).to_lowercase();
            if key.contains('@') {
                out.push((key, text));
            }
        }
    }
    out
}

fn parties(message: &Value, reply_to: &Value, own: &Value, all: bool) -> (String, String) {
    let mine: HashSet<_> = address_rows(own).into_iter().map(|(key, _)| key).collect();
    let mut seen = HashSet::new();
    let mut take = |rows: Vec<(String, String)>| {
        rows.into_iter()
            .filter_map(|(key, text)| (!mine.contains(&key) && seen.insert(key)).then_some(text))
            .collect::<Vec<_>>()
    };
    let mut authors = address_rows(reply_to);
    if authors.is_empty() {
        authors.extend(address_rows(&message["from"]).into_iter().take(1));
    }
    let authors = take(authors);
    let mut to = take(address_rows(&message["to"]));
    let mut cc = take(address_rows(&message["cc"]));
    if !authors.is_empty() {
        to.append(&mut cc);
        return (
            authors.join(", "),
            if all { to.join(", ") } else { String::new() },
        );
    }
    if !all {
        to.append(&mut cc);
    }
    (to.join(", "), cc.join(", "))
}

fn prefix_pattern(words: &str, counter: bool) -> Regex {
    let optional = if counter {
        format!(
            r"(?:{SPACE}*(?:\[{SPACE}*[0-9]{{1,6}}{SPACE}*\]|\({SPACE}*[0-9]{{1,6}}{SPACE}*\)))?"
        )
    } else {
        String::new()
    };
    let colon = if counter { "[:：]" } else { ":" };
    Regex::new(&format!(
        r"(?i)^(?:{words}){optional}{SPACE}*{colon}{SPACE}*"
    ))
    .unwrap()
}

static REPLY_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| prefix_pattern("re|aw|回覆|回复|回復|答覆|答复|返信", true));
static FORWARD_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| prefix_pattern("fwd|fw|wg|轉寄|转寄|轉發|转发|転送", true));
static STANDARD_REPLY: LazyLock<Regex> = LazyLock::new(|| prefix_pattern("re", false));
static STANDARD_FORWARD: LazyLock<Regex> = LazyLock::new(|| prefix_pattern("fwd|fw", false));

pub fn subject(input: &str, forward: bool) -> String {
    let folded = fold_header_breaks(trim(input));
    let text = trim(folded.as_ref());
    let (prefix, pattern, standard) = if forward {
        ("Fwd:", &*FORWARD_PREFIX, &*STANDARD_FORWARD)
    } else {
        ("Re:", &*REPLY_PREFIX, &*STANDARD_REPLY)
    };
    let mut rest = text;
    let mut count = 0;
    while let Some(found) = pattern.find(rest) {
        rest = &rest[found.end()..];
        count += 1;
    }
    if count == 1 && standard.is_match(text) {
        text.to_owned()
    } else if rest.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix} {rest}")
    }
}

/// Compose seed fields that set the recipients, subject and reply linkage.
pub fn seed(message: &Value, kind: &str, own: &Value) -> Value {
    let forward = kind == "forward";
    let (to, cc) = if forward {
        (String::new(), String::new())
    } else {
        parties(message, &message["replyTo"], own, kind == "all")
    };
    let mut seed = json!({
        "kind": match kind { "forward" | "all" => kind, _ => "reply" },
        "sourceMessageId": crate::sanitize_inline_header(string(&message["id"])).into_owned(),
        "accountId": crate::sanitize_inline_header(string(&message["accountId"])).into_owned(),
        "to": to, "cc": cc, "subject": subject(string(&message["subject"]), forward),
    });
    if !forward {
        for (source, target) in [("messageId", "inReplyTo"), ("threadId", "threadId")] {
            if let Some(val) = message[source]
                .as_str()
                .map(trim)
                .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
            {
                seed[target] = json!(val);
            }
        }
    }
    seed
}

fn normalize_reference_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    let bare = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if bare.is_empty()
        || bare.contains('<')
        || bare.contains('>')
        || bare.chars().any(char::is_whitespace)
        || !bare.contains('@')
    {
        return None;
    }
    Some(format!("<{bare}>"))
}

fn collect_reference_tokens(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                let Some(raw) = item.as_str() else {
                    continue;
                };
                if let Some(norm) = normalize_reference_id(raw) {
                    out.push(norm);
                } else if !raw.chars().any(|c| c.is_control() && c != '\t') {
                    for part in raw.split([' ', '\t']).filter(|s| !s.is_empty()) {
                        if let Some(norm) = normalize_reference_id(part) {
                            out.push(norm);
                        }
                    }
                }
            }
        }
        Value::String(raw) if !raw.chars().any(|c| c.is_control() && c != '\t') => {
            for part in raw.split([' ', '\t']).filter(|s| !s.is_empty()) {
                if let Some(norm) = normalize_reference_id(part) {
                    out.push(norm);
                }
            }
        }
        _ => {}
    }
    out
}

/// Collect ordered, deduplicated RFC 5322 `References` tokens for a reply/reply-all seed (capped at 20).
pub fn reply_references(message: &Value) -> Vec<String> {
    let mut raw = collect_reference_tokens(&message["references"]);
    if raw.is_empty() {
        raw = collect_reference_tokens(&message["recipientHeaders"]["references"]);
    }
    if raw.is_empty() {
        raw = collect_reference_tokens(&message["inReplyTo"]);
    }
    let parent_ids = collect_reference_tokens(&message["messageId"]);
    raw.retain(|id| !parent_ids.contains(id));
    raw.extend(parent_ids);

    let mut seen = HashSet::new();
    let mut refs = Vec::new();
    for id in raw {
        if seen.insert(id.clone()) {
            refs.push(id);
        }
    }
    if refs.len() > 20 {
        let drop_mid = refs.len() - 19;
        refs.drain(1..drop_mid);
    }
    refs
}

/// Renderer applies the verified host context only when reopening a fresh seed.
pub fn contextual_parties(message: &Value, context: &Value, all: bool) -> (String, String) {
    let reply_to = if context["replyTo"].is_array() {
        &context["replyTo"]
    } else {
        &message["replyTo"]
    };
    parties(message, reply_to, &context["selfAddresses"], all)
}

fn has_unsafe_header_break(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\0' => return true,
            b'\r' => {
                if bytes.get(i + 1) != Some(&b'\n') {
                    return true;
                }
                if !matches!(bytes.get(i + 2), Some(b' ' | b'\t')) {
                    return true;
                }
                i += 3;
            }
            b'\n' => return true,
            _ => i += 1,
        }
    }
    false
}

/// Recipient and threading options at the host MIME boundary. A Compose seed supplies only
/// In-Reply-To; host callers can independently provide an array of References.
pub fn mime_fields(params: &Value) -> Value {
    let mut result = json!({});
    for key in ["to", "cc", "bcc"] {
        let recipients: Vec<_> = rows(&params[key])
            .iter()
            .filter_map(|item| {
                if let Some(raw) = item.as_str() {
                    if raw.contains(['\r', '\n', '\0']) {
                        return None;
                    }
                    let text = trim(raw);
                    return (!text.is_empty()).then(|| text.to_owned());
                }
                let email = string(crate::or(&item["address"], &item["email"]));
                if email.is_empty() || email.contains(['\r', '\n', '\0']) {
                    return None;
                }
                Some(crate::sender_preview(email, string(&item["name"])))
            })
            .collect();
        result[key] = json!(recipients);
    }
    if let Some(irt) = params["inReplyTo"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
    {
        result["inReplyTo"] = json!(irt);
    }
    if let Some(arr) = params["references"].as_array() {
        let refs: Vec<_> = arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !has_unsafe_header_break(s))
            .collect();
        result["references"] = json!(refs);
    }
    result
}

pub fn from_flags(flags: Option<&[Value]>) -> Value {
    let Some(flags) = flags else {
        return json!({ "replied": null, "forwarded": null });
    };
    let has = |key| {
        flags
            .iter()
            .any(|flag| string(flag).eq_ignore_ascii_case(key))
    };
    json!({ "replied": has("\\answered"), "forwarded": has("$forwarded") })
}

pub fn disposition_patch(value: &Value) -> Value {
    let mut patch = json!({});
    for key in ["replied", "forwarded"] {
        match value.get(key) {
            Some(Value::Bool(flag)) => patch[key] = json!(u8::from(*flag)),
            Some(Value::Null) => patch[key] = Value::Null,
            _ => {}
        }
    }
    patch
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_linkage_and_cross_field_order() {
        let message = json!({
            "id": "original", "threadId": "thread", "references": ["<older@x.test>"],
            "from": "fallback@x.test", "replyTo": [{ "address": "sender@x.test", "name": "A, B" }],
            "to": ["alias@x.test", "other@x.test", "SENDER@x.test"],
            "cc": ["OTHER@X.TEST", "last@x.test"], "subject": "AW[2]：Re: 標題",
        });
        let own = json!(["primary@x.test", "alias@x.test"]);
        let all = seed(&message, "all", &own);
        assert_eq!(all["to"], "\"A, B\" <sender@x.test>");
        assert_eq!(all["cc"], "other@x.test, last@x.test");
        assert_eq!(all["subject"], "Re: 標題");
        assert_eq!(all["threadId"], "thread");
        assert!(all.get("inReplyTo").is_none());
        assert!(all.get("references").is_none());

        let mut message = message;
        message["messageId"] = json!("<original@x.test>");
        assert_eq!(
            seed(&message, "reply", &own)["inReplyTo"],
            "<original@x.test>"
        );
        let forward = seed(&message, "forward", &own);
        assert_eq!(forward["to"], "");
        assert!(forward.get("inReplyTo").is_none());
        assert!(forward.get("threadId").is_none());
    }

    #[test]
    fn reply_references_orders_dedups_filters_control_chars_and_caps_at_20() {
        let mut many_refs = Vec::new();
        for i in 0..25 {
            many_refs.push(json!(format!("<ref-{i}@example.test>")));
        }
        many_refs.push(json!("<ref-0@example.test>"));
        many_refs.push(json!("<bad\r\n@evil.test>"));
        let msg = json!({
            "messageId": "<cur@example.test>",
            "inReplyTo": "<parent@example.test>",
            "recipientHeaders": { "references": many_refs },
        });
        let refs = reply_references(&msg);
        assert_eq!(refs.len(), 20);
        assert_eq!(
            refs.first().map(String::as_str),
            Some("<ref-0@example.test>")
        );
        assert_eq!(refs.last().map(String::as_str), Some("<cur@example.test>"));
        assert!(refs.iter().all(|r| !r.contains('\r') && !r.contains('\n')));

        let fallback = json!({
            "messageId": "<child@example.test>",
            "inReplyTo": "<root@example.test>",
            "recipientHeaders": {},
        });
        assert_eq!(
            reply_references(&fallback),
            vec![
                "<root@example.test>".to_string(),
                "<child@example.test>".to_string()
            ]
        );
    }

    #[test]
    fn reply_references_keeps_case_distinct_ids_and_ends_with_exact_parent() {
        let ancestor = "<Report@example.invalid>";
        let parent = "<report@example.invalid>";
        for references in [json!([ancestor]), json!([parent, ancestor, parent])] {
            let message = json!({ "references": references, "messageId": parent });
            assert_eq!(reply_references(&message), [ancestor, parent]);
        }
    }

    #[test]
    fn reply_all_splits_mixed_multi_address_strings_filters_self_and_dedups() {
        let own = json!(["me@example.test"]);

        // Order 1: peer first, self second.
        let msg_peer_first = json!({
            "id": "m1",
            "from": "Sender <sender@example.test>",
            "replyTo": [],
            "to": ["\"Doe, Jane\" <jane@example.test>, Me <me@example.test>, bob@example.test"],
            "cc": ["ME@EXAMPLE.TEST, Carol <carol@example.test>, \"Doe, Jane\" <JANE@example.test>"],
            "subject": "Status"
        });
        let all_1 = seed(&msg_peer_first, "all", &own);
        assert_eq!(all_1["to"], "Sender <sender@example.test>");
        assert_eq!(
            all_1["cc"],
            "\"Doe, Jane\" <jane@example.test>, bob@example.test, Carol <carol@example.test>"
        );

        // Order 2: self first, peer second (including unquoted display-name commas).
        let msg_self_first = json!({
            "id": "m2",
            "from": "Sender <sender@example.test>",
            "replyTo": [],
            "to": ["Me <me@example.test>, \"Doe, Jane\" <jane@example.test>, Peer, One <peer@example.test>"],
            "cc": ["Carol <carol@example.test>, me@example.test, Bob <bob@example.test>"],
            "subject": "Status"
        });
        let all_2 = seed(&msg_self_first, "all", &own);
        assert_eq!(all_2["to"], "Sender <sender@example.test>");
        assert_eq!(
            all_2["cc"],
            "\"Doe, Jane\" <jane@example.test>, Peer, One <peer@example.test>, Carol <carol@example.test>, Bob <bob@example.test>"
        );
    }

    #[test]
    fn r13_s9_reply_seed_and_mime_fields_block_non_string_names_and_header_injection_preserving_parity(
    ) {
        let msg = json!({
            "id": "src-1\r\nX-Bad: 1",
            "accountId": "acct-1\0",
            "subject": "Re: Quarterly\r\nBcc: evil@attacker.test",
            "messageId": "<id@x.test>\r\nBcc: evil@attacker.test",
            "threadId": true,
            "replyTo": [
                { "address": "alice@x.test", "name": true },
                { "address": "num@x.test", "name": 42 },
                { "address": "obj@x.test", "name": { "nested": 1 } },
                { "address": "desk@work.invalid", "name": "Desk" },
                { "address": "bad@x.test\r\nCc: evil@x.test", "name": "BadAddr" }
            ],
            "to": [
                "Eve\r\nBcc: evil@x.test <eve@x.test>",
                "Injected <in@x.test\r\nCc: evil@x.test>"
            ]
        });
        let s = seed(&msg, "all", &json!([]));
        assert_eq!(s["sourceMessageId"], "src-1X-Bad: 1");
        assert_eq!(s["accountId"], "acct-1");
        assert_eq!(s["subject"], "Re: Quarterly Bcc: evil@attacker.test");
        assert!(s.get("inReplyTo").is_none());
        assert!(s.get("threadId").is_none());
        assert_eq!(
            s["to"],
            "alice@x.test, num@x.test, obj@x.test, \"Desk\" <desk@work.invalid>"
        );
        assert_eq!(s["cc"], "Eve Bcc: evil@x.test <eve@x.test>");

        let msg_non_str_id = json!({
            "id": "m2",
            "accountId": "a2",
            "messageId": 999,
            "threadId": "thr\nX-Bad: 1",
            "from": "sender@x.test",
            "subject": "Hello"
        });
        let s2 = seed(&msg_non_str_id, "reply", &json!([]));
        assert!(s2.get("inReplyTo").is_none());
        assert!(s2.get("threadId").is_none());

        assert_eq!(
            crate::sender_preview("alice@x.test\r\nBcc: e@x.test", "Bob\r\nCc: y@x.test\0"),
            "BobCc: y@x.test <alice@x.testBcc: e@x.test>"
        );
        assert_eq!(
            crate::sender_preview("alice@x.test", "\r\n\0"),
            "alice@x.test"
        );

        let mime = mime_fields(&json!({
            "to": [
                "Ok <ok@work.invalid>",
                "Injected <bad@x.test>\r\nBcc: evil@x.test",
                { "email": "obj@work.invalid", "name": "Obj\r\nX-Evil: 1" },
                { "address": "bad-obj@x.test\nCc: evil@x.test", "name": "BadObj" }
            ],
            "cc": ["cc\0@x.test", "good-cc@work.invalid"],
            "bcc": [{ "email": "bad-bcc@x.test\r", "name": "Bcc" }],
            "inReplyTo": "bare@id.invalid",
            "references": [
                " <root @ id.invalid>\r\n parent@id.invalid",
                "<bad\r\n@evil.test>",
                "<id>\r\nBcc: evil@x.test",
                "<trailing>\r\n",
                "<bare-lf>\n<next>",
                "<bare-cr>\r<next>",
                "<nul\0@x.test>",
                123
            ]
        }));
        assert_eq!(
            mime["to"],
            json!(["Ok <ok@work.invalid>", "ObjX-Evil: 1 <obj@work.invalid>"])
        );
        assert_eq!(mime["cc"], json!(["good-cc@work.invalid"]));
        assert_eq!(mime["bcc"], json!([]));
        assert_eq!(mime["inReplyTo"], json!("bare@id.invalid"));
        assert_eq!(
            mime["references"],
            json!([" <root @ id.invalid>\r\n parent@id.invalid"])
        );

        let blocked_irt = mime_fields(&json!({
            "inReplyTo": "<id@x.test>\r\nX-Evil: 1"
        }));
        assert!(blocked_irt.get("inReplyTo").is_none());
        let bool_irt = mime_fields(&json!({
            "inReplyTo": true
        }));
        assert!(bool_irt.get("inReplyTo").is_none());
    }

    #[test]
    fn w7_rust3_unclosed_quote_avoids_quadratic_scan_and_preserves_parsing() {
        // Normal quoted display names with escaped quotes still work identically.
        assert_eq!(
            last_angled("\"A \\\"<ignored@x.test>\\\" B\" <real@x.test>"),
            Some("real@x.test")
        );
        assert_eq!(
            split_address_list("\"Doe, \\\"J\\\"\" <jane@x.test>, bob@x.test"),
            vec!["\"Doe, \\\"J\\\"\" <jane@x.test>", "bob@x.test"]
        );

        // Adversarial unclosed quote followed by many escaped quotes: O(n^2) takes seconds,
        // O(n) finishes in a few milliseconds.
        let adversarial = format!("\"{} <real@x.test>, bob@x.test", "\\\"".repeat(12_000));
        let started = std::time::Instant::now();
        let angled = last_angled(&adversarial);
        let split = split_address_list(&adversarial);
        let elapsed = started.elapsed();
        assert_eq!(angled, Some("real@x.test"));
        assert_eq!(split.len(), 2);
        assert_eq!(split[1], "bob@x.test");
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "unclosed quote scan took {:?}, expected linear time",
            elapsed
        );
    }

    #[test]
    fn w17_rust2_rfc5322_comments_reply_all_self_exclusion_splitting_and_linear_bounds() {
        let own = json!(["me@example.test"]);

        // 1. Bare address with trailing comment must still self-exclude and deduplicate.
        let msg_self_comment = json!({
            "id": "m-self-comment",
            "from": "Sender <sender@example.test>",
            "replyTo": [],
            "to": ["me@example.test (Work)", "bob@example.test (Team)"],
            "cc": ["BOB@EXAMPLE.TEST", "carol@example.test"],
            "subject": "Comments"
        });
        let all_self = seed(&msg_self_comment, "all", &own);
        assert_eq!(all_self["to"], "Sender <sender@example.test>");
        assert_eq!(
            all_self["cc"],
            "bob@example.test (Team), carol@example.test"
        );

        // 2. Commas and '@' inside balanced comments must not split recipients.
        assert_eq!(
            split_address_list("alice@example.test (Doe, Jane), bob@example.test"),
            vec!["alice@example.test (Doe, Jane)", "bob@example.test"]
        );
        assert_eq!(
            split_address_list("(Team @ HQ, Ops) <ops@example.test>, bob@example.test"),
            vec!["(Team @ HQ, Ops) <ops@example.test>", "bob@example.test"]
        );
        assert_eq!(
            split_address_list("alice@example.test (Team (A\\), B), HQ), bob@example.test"),
            vec!["alice@example.test (Team (A\\), B), HQ)", "bob@example.test"]
        );

        // 3. Angle brackets inside comments must not hijack last_angled or drop the sender.
        assert_eq!(
            last_angled("Alice <alice@example.test> (Team <Ops>)"),
            Some("alice@example.test")
        );
        assert_eq!(
            last_angled("Alice <alice@example.test> (Team (\\) <Ops>))"),
            Some("alice@example.test")
        );
        let msg_comment_angle = json!({
            "id": "m-comment-angle",
            "from": "Alice <alice@example.test> (Team <Ops>)",
            "replyTo": [],
            "to": ["alice@example.test (Doe, Jane), bob@example.test"],
            "cc": [],
            "subject": "Angle in comment"
        });
        let all_angle = seed(&msg_comment_angle, "all", &own);
        assert_eq!(all_angle["to"], "Alice <alice@example.test> (Team <Ops>)");
        assert_eq!(all_angle["cc"], "bob@example.test");

        // 4. Adversarial unclosed comments stay strictly O(n).
        let adversarial = format!("{} <real@x.test>, bob@x.test", "(".repeat(20_000));
        let started = std::time::Instant::now();
        let angled = last_angled(&adversarial);
        let split = split_address_list(&adversarial);
        let elapsed = started.elapsed();
        assert_eq!(angled, Some("real@x.test"));
        assert_eq!(split.len(), 2);
        assert_eq!(split[1], "bob@x.test");
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "unclosed comment scan took {:?}, expected linear time",
            elapsed
        );
    }
}
