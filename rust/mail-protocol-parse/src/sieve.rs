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
    let dates: Vec<_> = DATES.captures_iter(body).take(3).collect();
    let command = if dated {
        if !(1..=2).contains(&dates.len()) {
            return None;
        }
        let block = BLOCK.captures(body)?.get(1)?.as_str();
        block.strip_prefix("  ").unwrap_or(block)
    } else {
        if !dates.is_empty() {
            return None;
        }
        body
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
    let date = |op| {
        dates
            .iter()
            .find(|m| &m[1] == op)
            .map(|m| format!("{}T00:00:00.000Z", &m[2]))
            .unwrap_or_default()
    };
    Some(Vacation {
        mode: if dated { "scheduled" } else { "always" },
        subject,
        message,
        start: date("ge"),
        end: date("lt"),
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
    lines
        .iter()
        .filter(|line| !terminal(line))
        .map(|line| {
            let (name, tail) = quoted(line)?;
            match tail {
                "" | " ACTIVE" => Some(Script {
                    name,
                    active: !tail.is_empty(),
                }),
                _ => None,
            }
        })
        .collect()
}
