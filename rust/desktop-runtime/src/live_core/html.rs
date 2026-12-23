use morrow_receipt_pdf::document;

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "basefont"
            | "bgsound"
            | "br"
            | "col"
            | "embed"
            | "frame"
            | "hr"
            | "img"
            | "input"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_rawtext_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "style" | "xmp" | "noembed" | "noframes" | "noscript" | "textarea" | "title"
    )
}

pub fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = bytes[i + 1..].iter().take(16).position(|&b| b == b';') {
                let entity = &input[i + 1..i + 1 + semi_rel];
                let decoded = if let Some(num) = entity.strip_prefix('#') {
                    let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
                        (!hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                            .then(|| u32::from_str_radix(hex, 16).ok())
                            .flatten()
                    } else {
                        (!num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()))
                            .then(|| num.parse::<u32>().ok())
                            .flatten()
                    };
                    code.map(|n| {
                        if n == 0 {
                            '\u{FFFD}'
                        } else {
                            char::from_u32(n).unwrap_or('\u{FFFD}')
                        }
                    })
                } else {
                    match entity.to_ascii_lowercase().as_str() {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" | "#39" => Some('\''),
                        "nbsp" => Some('\u{00a0}'),
                        _ => None,
                    }
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi_rel + 2;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid UTF-8 char");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_comment_end(html: &str, after_bang_dash_dash: usize) -> usize {
    let rest = &html[after_bang_dash_dash..];
    if rest.starts_with('>') {
        return after_bang_dash_dash + 1;
    }
    if rest.starts_with("->") {
        return after_bang_dash_dash + 2;
    }
    rest.find("-->")
        .map_or(html.len(), |rel| after_bang_dash_dash + rel + 3)
}

fn find_rawtext_end(html: &str, start: usize, tag: &str) -> Option<(usize, usize)> {
    let bytes = html.as_bytes();
    let mut pos = start;
    while let Some(rel) = html[pos..].find("</") {
        let candidate = pos + rel + 2;
        let end_name = candidate + tag.len();
        if end_name < bytes.len()
            && bytes[candidate..end_name].eq_ignore_ascii_case(tag.as_bytes())
            && (bytes[end_name].is_ascii_whitespace() || matches!(bytes[end_name], b'/' | b'>'))
        {
            let close_gt = html[end_name..]
                .find('>')
                .map_or(html.len(), |gt| end_name + gt + 1);
            return Some((pos + rel, close_gt));
        }
        pos = candidate;
    }
    None
}

fn close_matching_tag(
    tag: &str,
    open_tags: &mut Vec<String>,
    events: &mut Vec<document::HtmlEvent>,
) {
    let Some(pos) = open_tags.iter().rposition(|open| open == tag) else {
        return;
    };
    while open_tags.len() > pos {
        if let Some(popped) = open_tags.pop() {
            events.push(document::HtmlEvent::Close { tag: popped });
        }
    }
}

fn close_implied_tags(
    incoming: &str,
    open_tags: &mut Vec<String>,
    events: &mut Vec<document::HtmlEvent>,
) {
    let should_close = |top: &str| match incoming {
        "p" => top == "p",
        "li" => top == "li",
        "dt" | "dd" => matches!(top, "dt" | "dd"),
        "td" | "th" => matches!(top, "td" | "th"),
        "tr" => matches!(top, "td" | "th" | "tr"),
        "thead" | "tbody" | "tfoot" => {
            matches!(top, "td" | "th" | "tr" | "thead" | "tbody" | "tfoot")
        }
        _ => false,
    };
    while let Some(top) = open_tags.last() {
        if !should_close(top) {
            break;
        }
        if let Some(popped) = open_tags.pop() {
            events.push(document::HtmlEvent::Close { tag: popped });
        }
    }
}

struct ParsedOpenTag {
    end_cursor: usize,
    tag: String,
    self_closing: bool,
    hidden: bool,
    style: Option<String>,
    colspan: Option<String>,
    rowspan: Option<String>,
}

fn parse_open_tag(html: &str, tag_start: usize) -> Option<ParsedOpenTag> {
    let bytes = html.as_bytes();
    let mut pos = tag_start;
    while pos < bytes.len()
        && (bytes[pos].is_ascii_alphanumeric() || matches!(bytes[pos], b'-' | b':'))
    {
        pos += 1;
    }
    if pos == tag_start {
        return None;
    }
    let tag = html[tag_start..pos].to_ascii_lowercase();
    let mut hidden = false;
    let mut styles = Vec::new();
    let mut colspan = None;
    let mut rowspan = None;

    while pos < bytes.len() {
        let iter_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
        if bytes[pos] == b'>' {
            return Some(ParsedOpenTag {
                end_cursor: pos + 1,
                tag,
                self_closing: false,
                hidden,
                style: (!styles.is_empty()).then(|| styles.join(";")),
                colspan,
                rowspan,
            });
        }
        if bytes[pos] == b'/' {
            pos += 1;
            if pos < bytes.len() && bytes[pos] == b'>' {
                return Some(ParsedOpenTag {
                    end_cursor: pos + 1,
                    tag,
                    self_closing: true,
                    hidden,
                    style: (!styles.is_empty()).then(|| styles.join(";")),
                    colspan,
                    rowspan,
                });
            }
            continue;
        }
        let name_start = pos;
        while pos < bytes.len()
            && !bytes[pos].is_ascii_whitespace()
            && !matches!(bytes[pos], b'=' | b'/' | b'>')
        {
            pos += 1;
        }
        let attr_name = html[name_start..pos].to_ascii_lowercase();
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let mut attr_value = String::new();
        if pos < bytes.len() && bytes[pos] == b'=' {
            pos += 1;
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            if pos >= bytes.len() {
                return None;
            }
            if matches!(bytes[pos], b'"' | b'\'') {
                let quote = bytes[pos];
                pos += 1;
                let val_start = pos;
                while pos < bytes.len() && bytes[pos] != quote {
                    pos += 1;
                }
                if pos >= bytes.len() {
                    return None;
                }
                attr_value = decode_html_entities(&html[val_start..pos]);
                pos += 1;
            } else {
                let val_start = pos;
                while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() && bytes[pos] != b'>' {
                    pos += 1;
                }
                attr_value = decode_html_entities(&html[val_start..pos]);
            }
        }
        match attr_name.as_str() {
            "hidden" => hidden = true,
            "style" if !attr_value.is_empty() => styles.push(attr_value),
            "colspan" => colspan = Some(attr_value),
            "rowspan" => rowspan = Some(attr_value),
            _ => {}
        }
        if pos == iter_start {
            pos += 1;
        }
    }
    None
}

/// Tokenize HTML with quote-aware attributes, comments, rawtext/RCDATA boundaries,
/// void/implied tags, and HTML entity decoding aligned with htmlparser2.
pub fn tokenize_simple_html(html: &str) -> Vec<document::HtmlEvent> {
    let mut events = Vec::new();
    let mut open_tags = Vec::<String>::new();
    let bytes = html.as_bytes();
    let last_gt = html.rfind('>');
    let failed_open_tag_scan_limit = html.len().saturating_mul(2).max(4096);
    let mut failed_open_tag_scan_bytes: usize = 0;
    let mut cursor = 0;

    while cursor < html.len() {
        let Some(rel_lt) = html[cursor..].find('<') else {
            events.push(document::HtmlEvent::Text {
                text: decode_html_entities(&html[cursor..]),
            });
            break;
        };
        if rel_lt > 0 {
            events.push(document::HtmlEvent::Text {
                text: decode_html_entities(&html[cursor..cursor + rel_lt]),
            });
        }
        let tag_start = cursor + rel_lt + 1;
        if tag_start >= bytes.len() {
            events.push(document::HtmlEvent::Text {
                text: "<".to_owned(),
            });
            break;
        }
        if html[tag_start..].starts_with("!--") {
            cursor = find_comment_end(html, tag_start + 3);
            continue;
        }
        if matches!(bytes[tag_start], b'!' | b'?') {
            cursor = html[tag_start..]
                .find('>')
                .map_or(html.len(), |gt| tag_start + gt + 1);
            continue;
        }
        if bytes[tag_start] == b'/' {
            let name_start = tag_start + 1;
            if name_start < bytes.len() && bytes[name_start].is_ascii_alphabetic() {
                let mut name_end = name_start;
                while name_end < bytes.len()
                    && (bytes[name_end].is_ascii_alphanumeric()
                        || matches!(bytes[name_end], b'-' | b':'))
                {
                    name_end += 1;
                }
                let tag = html[name_start..name_end].to_ascii_lowercase();
                let Some(rel_gt) = html[name_end..].find('>') else {
                    break;
                };
                cursor = name_end + rel_gt + 1;
                if !is_void_tag(&tag) {
                    close_matching_tag(&tag, &mut open_tags, &mut events);
                }
            } else {
                cursor = html[name_start..]
                    .find('>')
                    .map_or(html.len(), |gt| name_start + gt + 1);
            }
            continue;
        }
        if !bytes[tag_start].is_ascii_alphabetic() {
            events.push(document::HtmlEvent::Text {
                text: "<".to_owned(),
            });
            cursor = tag_start;
            continue;
        }
        if last_gt.is_none_or(|gt| gt < tag_start)
            || failed_open_tag_scan_bytes >= failed_open_tag_scan_limit
        {
            events.push(document::HtmlEvent::Text {
                text: "<".to_owned(),
            });
            cursor = tag_start;
            continue;
        }
        let Some(parsed) = parse_open_tag(html, tag_start) else {
            failed_open_tag_scan_bytes =
                failed_open_tag_scan_bytes.saturating_add(html.len().saturating_sub(tag_start));
            events.push(document::HtmlEvent::Text {
                text: "<".to_owned(),
            });
            cursor = tag_start;
            continue;
        };
        cursor = parsed.end_cursor;
        close_implied_tags(&parsed.tag, &mut open_tags, &mut events);
        let tag = parsed.tag;
        let is_raw = is_rawtext_tag(&tag);
        events.push(document::HtmlEvent::Open {
            tag: tag.clone(),
            hidden: parsed.hidden,
            style: parsed.style,
            colspan: parsed.colspan,
            rowspan: parsed.rowspan,
        });
        if is_void_tag(&tag) || (parsed.self_closing && !is_raw) {
            events.push(document::HtmlEvent::Close { tag });
            continue;
        }
        open_tags.push(tag.clone());
        if is_raw {
            if let Some((text_end, next_cursor)) = find_rawtext_end(html, cursor, &tag) {
                if text_end > cursor {
                    let raw = &html[cursor..text_end];
                    let text = if matches!(tag.as_str(), "textarea" | "title") {
                        decode_html_entities(raw)
                    } else {
                        raw.to_owned()
                    };
                    events.push(document::HtmlEvent::Text { text });
                }
                cursor = next_cursor;
                close_matching_tag(&tag, &mut open_tags, &mut events);
            } else {
                if cursor < html.len() {
                    let raw = &html[cursor..];
                    let text = if matches!(tag.as_str(), "textarea" | "title") {
                        decode_html_entities(raw)
                    } else {
                        raw.to_owned()
                    };
                    events.push(document::HtmlEvent::Text { text });
                }
                cursor = html.len();
            }
        }
    }
    while let Some(tag) = open_tags.pop() {
        events.push(document::HtmlEvent::Close { tag });
    }
    events
}

pub fn receipt_render_script_blocked(
    loaded: bool,
    saw_executed_title: bool,
    raw_probe: Option<&str>,
    probe_error: Option<&str>,
) -> bool {
    if !loaded || saw_executed_title {
        return false;
    }
    if let Some(raw) = raw_probe {
        return matches!(raw, "" | "\"\"" | "\"clean\"" | "null");
    }
    probe_error.is_some()
}
