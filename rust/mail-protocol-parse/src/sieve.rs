//! ManageSieve vacation rule and finite response parsing.
use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

const MAX_SCRIPT: usize = 32_768;
const PLAIN: &str = "require [\"vacation\"];\n";
const DATED: &str = "require [\"vacation\", \"date\", \"relational\"];\n";
const DATE: &str = r#"currentdate :value "(?:ge|lt)" :zone "\+0000" "date" "#;

static DATES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"currentdate :value "(ge|lt)" :zone "\+0000" "date" "([0-9]{4}-[0-9]{2}-[0-9]{2})""#,
    )
    .unwrap()
});
static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    let test = format!(r#"{DATE}"[0-9-]+""#);
    Regex::new(&format!(
        r"^if (?:allof \(\n  {test},\n  {test}\n\)|{test}) \{{\n(?s:(.*))\}}\n$"
    ))
    .unwrap()
});
static LITERAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{([0-9]+)\+?\}$").unwrap());
static STANDALONE_LITERAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\{([0-9]+)\+?\}$").unwrap());

fn valid_iso_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let Ok(year) = value[0..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = value[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = value[8..10].parse::<u32>() else {
        return false;
    };
    let is_leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    (1..=max_day).contains(&day)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Vacation {
    pub mode: &'static str,
    pub subject: String,
    pub message: String,
    pub start: String,
    pub end: String,
}

fn quoted(source: &str) -> Option<(String, &str)> {
    let mut chars = source.strip_prefix('"')?.char_indices();
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, &source[i + 2..])),
            '\\' => {
                let (_, next) = chars.next()?;
                if matches!(next, '\r' | '\n' | '\u{2028}' | '\u{2029}') {
                    return None;
                }
                out.push(next);
            }
            _ => out.push(c),
        }
    }
    None
}

/// Recognize scripts produced by the vacation editor, including CRLF transport.
pub fn parse_vacation(script: &str) -> Option<Vacation> {
    if script.encode_utf16().count() > MAX_SCRIPT {
        return None;
    }
    let normalized = script.replace("\r\n", "\n");
    let (body, dated) = if let Some(body) = normalized.strip_prefix(PLAIN) {
        (body, false)
    } else {
        (normalized.strip_prefix(DATED)?, true)
    };
    let (start, end, command) = if dated {
        let caps = BLOCK.captures(body)?;
        let block_match = caps.get(1)?;
        let header = &body[..block_match.start()];
        let expected_dates = if header.starts_with("if allof (") {
            2
        } else {
            1
        };
        let dates: Vec<_> = DATES.captures_iter(header).collect();
        if dates.len() != expected_dates {
            return None;
        }
        let mut start = None;
        let mut end = None;
        for m in &dates {
            let op = &m[1];
            let raw_date = &m[2];
            if !valid_iso_date(raw_date) {
                return None;
            }
            let iso = format!("{raw_date}T00:00:00.000Z");
            match op {
                "ge" => {
                    if start.replace(iso).is_some() {
                        return None;
                    }
                }
                "lt" => {
                    if end.replace(iso).is_some() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        let block = block_match.as_str();
        (
            start.unwrap_or_default(),
            end.unwrap_or_default(),
            block.strip_prefix("  ").unwrap_or(block),
        )
    } else {
        (String::new(), String::new(), body)
    };
    let mut rest = command.strip_prefix("vacation :days 1 ")?;
    let mut subject = String::new();
    if let Some(value) = rest.strip_prefix(":subject ") {
        let (text, tail) = quoted(value)?;
        subject = text;
        rest = tail.strip_prefix(' ')?;
    }
    let message = if let Some(text) = rest
        .strip_prefix("text:")
        .filter(|text| text.starts_with('\n'))
    {
        let (message, tail) = text.split_once("\n.\n;")?;
        if tail != "\n" {
            return None;
        }
        let message = message.strip_prefix('\n').unwrap_or(message);
        let message = message.strip_suffix('\n').unwrap_or(message);
        message
            .split('\n')
            .map(|line| {
                if line.starts_with("..") {
                    &line[1..]
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        let (message, tail) = quoted(rest)?;
        if tail != ";\n" {
            return None;
        }
        message
    };
    Some(Vacation {
        mode: if dated { "scheduled" } else { "always" },
        subject,
        message,
        start,
        end,
    })
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Response {
    pub lines: Vec<String>,
    pub consumed: usize,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResponseError {
    Incomplete,
    OversizedScript,
    InvalidResponse,
    OversizedResponse,
}

fn terminal(line: &str) -> bool {
    let code = line.split(' ').next().unwrap_or("");
    ["OK", "NO", "BYE"]
        .iter()
        .any(|status| code.eq_ignore_ascii_case(status))
}

/// Parse one response from a bounded snapshot of the receive buffer.
/// Bytes after its terminal status belong to the next response.
pub fn parse_response(source: &[u8]) -> Result<Response, ResponseError> {
    if source.len() > 65_536 {
        return Err(ResponseError::OversizedResponse);
    }
    let mut rest = source;
    let mut lines = Vec::new();
    while lines.len() < 80 {
        let Some(end) = rest.windows(2).position(|pair| pair == b"\r\n") else {
            return Err(if rest.len() > 8192 {
                ResponseError::InvalidResponse
            } else {
                ResponseError::Incomplete
            });
        };
        let line = String::from_utf8_lossy(&rest[..end]);
        rest = &rest[end + 2..];
        let is_terminal = terminal(&line);
        if let Some(matched) = LITERAL.captures(&line) {
            let leading_literal = matched.get(0).is_some_and(|m| m.start() == 0);
            let length: usize = matched[1]
                .parse()
                .map_err(|_| ResponseError::OversizedScript)?;
            if length > MAX_SCRIPT {
                return Err(ResponseError::OversizedScript);
            }
            let literal = rest.get(..length).ok_or(ResponseError::Incomplete)?;
            rest = &rest[length..];
            lines.push(line.into_owned());
            lines.push(String::from_utf8_lossy(literal).into_owned());
            if is_terminal {
                let Some(after) = rest.strip_prefix(b"\r\n") else {
                    return Err(if rest.is_empty() || rest == b"\r" {
                        ResponseError::Incomplete
                    } else {
                        ResponseError::InvalidResponse
                    });
                };
                rest = after;
                return Ok(Response {
                    lines,
                    consumed: source.len() - rest.len(),
                });
            }
            if !rest.starts_with(b"\r\n") {
                if rest.is_empty() || rest == b"\r" {
                    return Err(ResponseError::Incomplete);
                }
                if leading_literal && rest.starts_with(b" ") {
                    let Some(tail_end) = rest.windows(2).position(|pair| pair == b"\r\n") else {
                        return Err(if rest.len() > 8192 {
                            ResponseError::InvalidResponse
                        } else {
                            ResponseError::Incomplete
                        });
                    };
                    let tail = String::from_utf8_lossy(&rest[..tail_end]);
                    let valid_continuation = tail == " ACTIVE"
                        || (tail.starts_with(" \"")
                            && quoted(&tail[1..]).is_some_and(|(_, after)| after.is_empty()))
                        || STANDALONE_LITERAL.is_match(&tail[1..]);
                    if !valid_continuation {
                        return Err(ResponseError::InvalidResponse);
                    }
                } else {
                    return Err(ResponseError::InvalidResponse);
                }
            }
        } else {
            lines.push(line.into_owned());
            if is_terminal {
                return Ok(Response {
                    lines,
                    consumed: source.len() - rest.len(),
                });
            }
        }
    }
    Err(ResponseError::InvalidResponse)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Script {
    pub name: String,
    pub active: bool,
}

/// Interpret the LISTSCRIPTS payload, rejecting unreadable rows.
pub fn parse_scripts(lines: &[String]) -> Option<Vec<Script>> {
    let mut scripts = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        if terminal(line) {
            i += if LITERAL.is_match(line) { 2 } else { 1 };
            continue;
        }
        if let Some(matched) = STANDALONE_LITERAL.captures(line) {
            let length: usize = matched[1].parse().ok()?;
            if length > MAX_SCRIPT {
                return None;
            }
            let name = lines.get(i + 1)?;
            if name.len() != length {
                return None;
            }
            let tail = lines.get(i + 2)?;
            let active = match tail.as_str() {
                "" => false,
                " ACTIVE" => true,
                _ => return None,
            };
            scripts.push(Script {
                name: name.clone(),
                active,
            });
            i += 3;
            continue;
        }
        let (name, tail) = quoted(line)?;
        match tail {
            "" | " ACTIVE" => scripts.push(Script {
                name,
                active: !tail.is_empty(),
            }),
            _ => return None,
        }
        i += 1;
    }
    Some(scripts)
}
