#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::process::ExitCode;

const MAX_INPUT: u64 = 512 * 1024;
const MAX_PAIRS: usize = 10_000;
type Rule = ([String; 4], Option<bool>);
type Message = ([String; 4], bool);

fn run() -> Option<()> {
    let mut input = Vec::new();
    io::stdin()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut input)
        .ok()?;
    if input.len() as u64 > MAX_INPUT {
        return None;
    }
    let (rules, messages): (Vec<Rule>, Vec<Message>) = serde_json::from_slice(&input).ok()?;
    let pairs = rules.len().checked_mul(messages.len())?;
    if pairs == 0 || pairs > MAX_PAIRS {
        return None;
    }

    let mut output = Vec::with_capacity(pairs + 6);
    output.extend_from_slice(b"IRM1:");
    for (fields, has_attachment) in &messages {
        for (needles, attachment) in &rules {
            let matched = attachment.is_none_or(|expected| expected == *has_attachment)
                && fields
                    .iter()
                    .zip(needles)
                    .all(|(field, needle)| field.contains(needle));
            output.push(if matched { b'1' } else { b'0' });
        }
    }
    output.push(b'\n');
    io::stdout().lock().write_all(&output).ok()
}

fn main() -> ExitCode {
    if run().is_some() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
