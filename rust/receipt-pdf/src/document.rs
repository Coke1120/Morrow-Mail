use chrono::{Datelike, Days, NaiveDate};
use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

const MAX_BODY_BYTES: usize = 512 * 1024;
const MAX_EXPLICIT_BREAKS: usize = 3000;
const ALLOWED: &str = "address article aside b blockquote br caption center code dd div dl dt em footer h1 h2 h3 h4 h5 h6 header hr i li main ol p pre s section small span strong sub sup table tbody td tfoot th thead tr u ul wbr";
const OMITTED: &str = "applet audio button canvas datalist embed head iframe math noembed noframes noscript object script select style svg template textarea title video xmp";
const LINE_TAGS: &str = "br div h1 h2 h3 h4 h5 h6 hr li p pre tr";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptError {
    TooLarge,
    NoText,
    Incomplete,
    TableSpan,
}

impl std::fmt::Display for ReceiptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "This message is too large for a receipt PDF. Open a shorter message.",
            Self::NoText => "This message has no readable text for a receipt PDF. Open a message with a text body.",
            Self::Incomplete => "The full message body is unavailable or has a warning. Open the message and resolve any download or decoding warning, then try again.",
            Self::TableSpan => "This message has a table with spans too large to print. Open a message with a smaller table.",
        })
    }
}

impl std::error::Error for ReceiptError {}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Email {
    pub subject: Option<String>,
    pub from_address: Option<String>,
    pub date: Option<String>,
    pub html_body: Option<String>,
    pub text_body: Option<String>,
    pub has_body: bool,
    pub body_complete: bool,
    pub body_warning: Option<String>,
    pub encoding_warning: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum HtmlEvent {
    Open {
        tag: String,
        hidden: bool,
        style: Option<String>,
        colspan: Option<String>,
        rowspan: Option<String>,
    },
    Close {
        tag: String,
    },
    Text {
        text: String,
    },
}

fn html_space(c: char) -> bool {
    // ECMAScript whitespace includes BOM and excludes NEL.
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

fn readable(text: &str) -> bool {
    static IGNORED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{Cf}\p{Cc}\uFFFD]").unwrap());
    text.chars()
        .any(|c| !html_space(c) && !IGNORED.is_match(c.encode_utf8(&mut [0; 4])))
}

fn escape(output: &mut String, text: &str) {
    for c in text.chars() {
        output.push_str(match c {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&#39;",
            _ => {
                output.push(c);
                continue;
            }
        });
    }
}

fn breaks(text: &str) -> usize {
    let bytes = text.as_bytes();
    bytes
        .iter()
        .enumerate()
        .filter(|&(i, byte)| {
            *byte == b'\r' || (*byte == b'\n' && (i == 0 || bytes[i - 1] != b'\r'))
        })
        .count()
}

fn spans(
    output: &mut String,
    colspan: Option<&str>,
    rowspan: Option<&str>,
) -> Result<(), ReceiptError> {
    for (name, value) in [("colspan", colspan), ("rowspan", rowspan)] {
        let value = value.unwrap_or("").trim_matches(html_space);
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let significant = value.trim_start_matches('0');
        let value = if significant.is_empty() {
            0
        } else {
            significant
                .parse::<u8>()
                .ok()
                .filter(|&n| n <= 32)
                .ok_or(ReceiptError::TableSpan)?
        };
        if value > 0 || name == "rowspan" {
            use std::fmt::Write;
            write!(output, " {name}=\"{value}\"").unwrap();
        }
    }
    Ok(())
}

fn inert_html(
    output: &mut String,
    events: impl IntoIterator<Item = HtmlEvent>,
) -> Result<(), ReceiptError> {
    const SPACE: &str =
        r"[\x09-\x0d\x20\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]";
    static CSS_COMMENTS_OR_STRINGS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s)("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')|/\*(?:.*?\*/|.*$)"#).unwrap()
    });
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"(?:^|;){SPACE}*(?:display{SPACE}*:{SPACE}*none|visibility{SPACE}*:{SPACE}*hidden|mso-hide{SPACE}*:{SPACE}*all){SPACE}*(?:!{SPACE}*important{SPACE}*)?(?:;|$)"
        )).unwrap()
    });
    #[derive(Default)]
    struct Frame {
        skip: bool,
        tag: String,
        emit_close: bool,
        pre: bool,
    }
    let root = Frame::default();
    let mut stack = Vec::<Frame>::new();
    let (mut visible, mut line_count, mut event_count) = (false, 0, 0);
    for event in events {
        let parent = stack.last().unwrap_or(&root);
        if !matches!(event, HtmlEvent::Close { .. }) {
            event_count += 1;
            if event_count > 20_000 {
                return Err(ReceiptError::TooLarge);
            }
        }
        match event {
            HtmlEvent::Open {
                tag,
                hidden,
                style,
                colspan,
                rowspan,
            } => {
                if stack.len() >= 96 {
                    return Err(ReceiptError::TooLarge);
                }
                let tag = tag.to_ascii_lowercase();
                let skip = parent.skip
                    || hidden
                    || OMITTED.split(' ').any(|item| item == tag)
                    || style.is_some_and(|mut style| {
                        style.make_ascii_lowercase();
                        HIDDEN.is_match(&CSS_COMMENTS_OR_STRINGS.replace_all(&style, "${1} "))
                    });
                let pre = tag == "pre" || parent.pre;
                let emit = !skip && ALLOWED.split(' ').any(|item| item == tag);
                if emit {
                    if LINE_TAGS.split(' ').any(|item| item == tag) {
                        line_count += 1;
                        if line_count > MAX_EXPLICIT_BREAKS {
                            return Err(ReceiptError::TooLarge);
                        }
                    }
                    output.push('<');
                    output.push_str(&tag);
                    if matches!(tag.as_str(), "td" | "th") {
                        spans(output, colspan.as_deref(), rowspan.as_deref())?;
                    }
                    output.push('>');
                }
                let emit_close = emit && !matches!(tag.as_str(), "br" | "hr" | "wbr");
                stack.push(Frame {
                    skip,
                    tag,
                    emit_close,
                    pre,
                });
            }
            HtmlEvent::Close { tag } => {
                let tag = tag.to_ascii_lowercase();
                let frame = stack
                    .pop()
                    .filter(|frame| frame.tag == tag)
                    .ok_or(ReceiptError::NoText)?;
                if frame.emit_close {
                    output.push_str("</");
                    output.push_str(&tag);
                    output.push('>');
                }
            }
            HtmlEvent::Text { text } if !parent.skip => {
                if parent.pre {
                    line_count += breaks(&text);
                    if line_count > MAX_EXPLICIT_BREAKS {
                        return Err(ReceiptError::TooLarge);
                    }
                }
                visible |= readable(&text);
                escape(output, &text);
            }
            HtmlEvent::Text { .. } => {}
        }
    }
    if !stack.is_empty() || !visible {
        return Err(ReceiptError::NoText);
    }
    Ok(())
}

fn stored_date(date: &str) -> Option<String> {
    static FORMAT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})[Tt]([0-9]{2}):([0-9]{2}):([0-9]{2})(\.[0-9]+)?([Zz]|[+-][0-9]{2}:?[0-9]{2})?$").unwrap()
    });
    let captures = FORMAT.captures(date)?;
    let day: u32 = captures[3].parse().ok()?;
    let hour: u32 = captures[4].parse().ok()?;
    let minute: u32 = captures[5].parse().ok()?;
    let second: u32 = captures[6].parse().ok()?;
    let fraction = captures.get(7).map_or("", |value| value.as_str());
    let digits = fraction.strip_prefix('.').unwrap_or("");
    let millis = digits
        .bytes()
        .chain([b'0'; 3])
        .take(3)
        .fold(0, |n, digit| n * 10 + u32::from(digit - b'0'));
    if !(1..=31).contains(&day)
        || hour > 24
        || (hour == 24
            && (minute != 0 || second != 0 || fraction.bytes().skip(1).any(|n| n != b'0')))
    {
        return None;
    }
    let year: i32 = captures[1].parse().ok()?;
    let month: u32 = captures[2].parse().ok()?;
    let base_date = NaiveDate::from_ymd_opt(year, month, day)?;
    let adjusted_date = if hour == 24 {
        base_date.checked_add_days(Days::new(1))?
    } else {
        base_date
    };
    let date_time = adjusted_date.and_hms_milli_opt(hour % 24, minute, second, millis)?;
    let formatted_year = if date_time.year() > 9999 {
        format!("+{:06}", date_time.year())
    } else {
        format!("{:04}", date_time.year())
    };
    let normalized = format!(
        "{formatted_year}{}{fraction}",
        date_time.format("-%m-%d %H:%M:%S")
    );
    match captures.get(8).map(|value| value.as_str()) {
        None => Some(format!("{normalized} (time zone unavailable)")),
        Some("Z" | "z" | "-00:00" | "-0000") => Some(format!(
            "{formatted_year}{}",
            date_time.format("-%m-%d %H:%M:%S%.3f UTC")
        )),
        Some(offset) => {
            let hours = &offset[1..3];
            let minutes = &offset[offset.len() - 2..];
            if hours > "23" || minutes > "59" {
                return None;
            }
            Some(format!("{normalized} UTC{}{hours}:{minutes}", &offset[..1]))
        }
    }
}

/// Serialize the inert print document. The tokenizer supplies htmlparser2-compatible
/// decoded events when the HTML variant is requested. Chromium owns PDF encoding.
pub fn receipt_html<I: IntoIterator<Item = HtmlEvent>>(
    email: &Email,
    presentation: &str,
    tokenize: impl FnOnce(&str) -> I,
) -> Result<String, ReceiptError> {
    let subject = email
        .subject
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("(No subject)");
    let sender = email
        .from_address
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Unknown");
    if subject.len().saturating_add(sender.len()) > MAX_BODY_BYTES {
        return Err(ReceiptError::TooLarge);
    }
    if breaks(subject) > MAX_EXPLICIT_BREAKS {
        return Err(ReceiptError::TooLarge);
    }
    if !email.body_complete
        || !email.has_body
        || email.body_warning.as_ref().is_some_and(|s| !s.is_empty())
        || email
            .encoding_warning
            .as_ref()
            .is_some_and(|s| !s.is_empty())
    {
        return Err(ReceiptError::Incomplete);
    }
    let html = email.html_body.as_deref().unwrap_or("");
    let plain = email.text_body.as_deref().unwrap_or("");
    if html.len().saturating_add(plain.len()) > MAX_BODY_BYTES {
        return Err(ReceiptError::TooLarge);
    }

    let mut output = include_str!("print-header.html").replace("\r\n", "\n");
    escape(&mut output, subject);
    output.push_str("</h1>\n<p><strong>From:</strong> <bdi>");
    escape(&mut output, sender);
    output.push_str("</bdi></p>\n<p><strong>Date:</strong> ");
    let date = email.date.as_deref().and_then(stored_date);
    escape(&mut output, date.as_deref().unwrap_or("Unknown"));
    output.push_str("</p></header>\n<main dir=\"auto\">");

    match presentation {
        "html" => inert_html(&mut output, tokenize(html))?,
        "plain" if readable(plain) => {
            if breaks(plain) > MAX_EXPLICIT_BREAKS {
                return Err(ReceiptError::TooLarge);
            }
            output.push_str("<div class=\"plain\" dir=\"auto\">");
            escape(&mut output, plain);
            output.push_str("</div>");
        }
        _ => return Err(ReceiptError::NoText),
    }
    output.push_str("</main></body></html>");
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_is_escaped_and_the_html_parser_is_not_called() {
        let email = Email {
            has_body: true,
            body_complete: true,
            text_body: Some("收據 & <b>\x01".into()),
            ..Email::default()
        };
        let html = receipt_html(&email, "plain", |_| -> Vec<HtmlEvent> {
            panic!("unselected HTML")
        })
        .unwrap();
        assert!(html.contains("(No subject)"));
        assert!(html.contains("收據 &amp; &lt;b&gt;\x01"));
    }

    #[test]
    fn omits_hidden_preview_text_with_css_whitespace_and_comments() {
        let mut output = String::new();
        let mut events = vec![HtmlEvent::Text {
            text: "Receipt total".into(),
        }];
        for style in ["display: none ! important", "display/*x*/:none"] {
            events.extend([
                HtmlEvent::Open {
                    tag: "span".into(),
                    hidden: false,
                    style: Some(style.into()),
                    colspan: None,
                    rowspan: None,
                },
                HtmlEvent::Text { text: style.into() },
                HtmlEvent::Close { tag: "span".into() },
            ]);
        }
        inert_html(&mut output, events).unwrap();
        assert_eq!(output, "Receipt total");
    }

    #[test]
    fn subject_exceeding_max_explicit_breaks_is_rejected() {
        let ok_email = Email {
            subject: Some("\n".repeat(MAX_EXPLICIT_BREAKS)),
            has_body: true,
            body_complete: true,
            text_body: Some("Body".into()),
            ..Email::default()
        };
        assert!(receipt_html(&ok_email, "plain", |_| -> Vec<HtmlEvent> { vec![] }).is_ok());

        for sep in ["\n", "\r", "\r\n"] {
            let over_email = Email {
                subject: Some(sep.repeat(MAX_EXPLICIT_BREAKS + 1)),
                has_body: true,
                body_complete: true,
                text_body: Some("Body".into()),
                ..Email::default()
            };
            assert_eq!(
                receipt_html(&over_email, "plain", |_| -> Vec<HtmlEvent> { vec![] }),
                Err(ReceiptError::TooLarge)
            );
        }
    }

    #[test]
    fn stored_date_rejects_invalid_calendar_dates_instead_of_rolling_over() {
        for invalid in [
            "2026-02-31T10:00:00Z",
            "2026-02-29T10:00:00Z",
            "2026-04-31T10:00:00Z",
            "2026-06-31T12:30:00+08:00",
            "1900-02-29T00:00:00Z",
        ] {
            assert_eq!(stored_date(invalid), None, "expected rejection for {invalid}");
        }
        assert_eq!(
            stored_date("2024-02-29T10:00:00Z").as_deref(),
            Some("2024-02-29 10:00:00.000 UTC")
        );
        assert_eq!(
            stored_date("2024-02-29T24:00:00Z").as_deref(),
            Some("2024-03-01 00:00:00.000 UTC")
        );
    }

    #[test]
    fn stored_date_rolls_over_t24_consistently_for_offsets_and_missing_tz() {
        for (input, expected) in [
            (
                "2026-12-31T24:00:00",
                Some("2027-01-01 00:00:00 (time zone unavailable)"),
            ),
            (
                "2026-12-31T24:00:00.00",
                Some("2027-01-01 00:00:00.00 (time zone unavailable)"),
            ),
            (
                "2026-12-31T24:00:00+08:00",
                Some("2027-01-01 00:00:00 UTC+08:00"),
            ),
            (
                "2026-12-31T24:00:00.000-0500",
                Some("2027-01-01 00:00:00.000 UTC-05:00"),
            ),
            (
                "2024-02-29T24:00:00+08:00",
                Some("2024-03-01 00:00:00 UTC+08:00"),
            ),
            (
                "9999-12-31T24:00:00+08:00",
                Some("+010000-01-01 00:00:00 UTC+08:00"),
            ),
            (
                "9999-12-31T24:00:00",
                Some("+010000-01-01 00:00:00 (time zone unavailable)"),
            ),
            (
                "2026-01-01T01:00:00.01",
                Some("2026-01-01 01:00:00.01 (time zone unavailable)"),
            ),
            (
                "2026-12-05T09:14:02.001+0800",
                Some("2026-12-05 09:14:02.001 UTC+08:00"),
            ),
            ("2026-12-31T24:00:00.001+08:00", None),
            ("2026-12-31T24:00:00+24:00", None),
        ] {
            assert_eq!(
                stored_date(input).as_deref(),
                expected,
                "unexpected stored_date for {input}"
            );
        }
    }

    #[test]
    fn inert_html_normalizes_uppercase_and_mixed_case_tags() {
        let mut output = String::new();
        let events = vec![
            HtmlEvent::Open {
                tag: "SCRIPT".into(),
                hidden: false,
                style: None,
                colspan: None,
                rowspan: None,
            },
            HtmlEvent::Text {
                text: "alert(1)".into(),
            },
            HtmlEvent::Close {
                tag: "SCRIPT".into(),
            },
            HtmlEvent::Open {
                tag: "Style".into(),
                hidden: false,
                style: None,
                colspan: None,
                rowspan: None,
            },
            HtmlEvent::Text {
                text: "body{display:none}".into(),
            },
            HtmlEvent::Close {
                tag: "STYLE".into(),
            },
            HtmlEvent::Open {
                tag: "P".into(),
                hidden: false,
                style: None,
                colspan: None,
                rowspan: None,
            },
            HtmlEvent::Text {
                text: "Receipt".into(),
            },
            HtmlEvent::Close { tag: "P".into() },
            HtmlEvent::Open {
                tag: "DIV".into(),
                hidden: false,
                style: None,
                colspan: None,
                rowspan: None,
            },
            HtmlEvent::Text {
                text: "Total".into(),
            },
            HtmlEvent::Close { tag: "div".into() },
        ];
        inert_html(&mut output, events).unwrap();
        assert_eq!(output, "<p>Receipt</p><div>Total</div>");
    }

    #[test]
    fn inert_html_omits_unclosed_trailing_css_comment_hidden_text() {
        let mut output = String::new();
        let events = vec![
            HtmlEvent::Text {
                text: "Visible ".into(),
            },
            HtmlEvent::Open {
                tag: "span".into(),
                hidden: false,
                style: Some("display: none /* preheader".into()),
                colspan: None,
                rowspan: None,
            },
            HtmlEvent::Text {
                text: "secret preheader".into(),
            },
            HtmlEvent::Close { tag: "span".into() },
            HtmlEvent::Open {
                tag: "span".into(),
                hidden: false,
                style: Some("color: red; /* display: none".into()),
                colspan: None,
                rowspan: None,
            },
            HtmlEvent::Text {
                text: "kept".into(),
            },
            HtmlEvent::Close { tag: "span".into() },
        ];
        inert_html(&mut output, events).unwrap();
        assert_eq!(output, "Visible <span>kept</span>");
    }

    #[test]
    fn stored_date_accepts_lowercase_rfc3339_t_and_z() {
        assert_eq!(
            stored_date("2026-12-05t09:14:02z").as_deref(),
            Some("2026-12-05 09:14:02.000 UTC")
        );
        assert_eq!(
            stored_date("2026-12-05t09:14:02.5+08:00").as_deref(),
            Some("2026-12-05 09:14:02.5 UTC+08:00")
        );
        assert_eq!(
            stored_date("2026-12-31t24:00:00z").as_deref(),
            Some("2027-01-01 00:00:00.000 UTC")
        );
    }
}
