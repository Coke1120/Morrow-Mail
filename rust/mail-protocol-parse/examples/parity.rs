#![forbid(unsafe_code)]

use morrow_mail_protocol_parse::{dsn, list, sieve};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::BufReader;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum Case {
    Dsn { bytes: Vec<u8>, complete: bool },
    Vacation { script: String },
    SieveResponse { bytes: Vec<u8> },
    SieveScripts { lines: Vec<String> },
    List { bytes: Vec<u8> },
    Dkim { bytes: Vec<u8> },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cases: Vec<Case> = serde_json::from_reader(BufReader::new(std::io::stdin().lock()))?;
    let actual: Vec<Value> = cases
        .into_iter()
        .map(|case| match case {
            Case::Dsn { bytes, complete } => json!(dsn::from_report(&bytes, complete)),
            Case::Vacation { script } => json!(sieve::parse_vacation(&script)),
            Case::SieveResponse { bytes } => match sieve::parse_response(&bytes) {
                Ok(response) => json!(response),
                Err(error) => json!({ "error": error }),
            },
            Case::SieveScripts { lines } => json!(sieve::parse_scripts(&lines)),
            Case::List { bytes } => json!(list::parse_headers(&bytes)),
            Case::Dkim { bytes } => {
                json!(list::dkim_candidate(&bytes).map(|url| json!({ "url": url })))
            }
        })
        .collect();
    serde_json::to_writer(std::io::stdout().lock(), &actual)?;
    Ok(())
}
