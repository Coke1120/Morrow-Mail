#![forbid(unsafe_code)]

use morrow_mailbox_state::{followup, notifications, receipts, recipients, virtual_folders};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::io;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Case {
    Virtual {
        query: Map<String, Value>,
        accounts: Vec<virtual_folders::AccountPaths>,
    },
    Followup {
        source: followup::Source,
        candidates: Vec<followup::Candidate>,
        own: Vec<String>,
        due_at: i64,
        proposed_due_at: i64,
        now: i64,
        covered: bool,
    },
    Receipt {
        intended: receipts::Recipients,
        accepted: Vec<String>,
        rejected: Vec<String>,
        details: Vec<receipts::Rejection>,
    },
    Notify {
        gate: notifications::Admission,
        arrivals: Vec<notifications::Arrival>,
        batch: Vec<notifications::Entry>,
        flush_at: f64,
        supported: bool,
        preview: String,
    },
    Recipients {
        rows: Vec<recipients::Row>,
        query: String,
        locale: String,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cases: Vec<Case> = serde_json::from_reader(io::stdin().lock())?;
    let results = cases.into_iter().map(|case| {
        Ok(match case {
            Case::Virtual { query, accounts } => json!(virtual_folders::apply(query, &accounts)),
            Case::Followup { source, candidates, own, due_at, proposed_due_at, now, covered } => {
                let review = followup::review(&source, &candidates, &own);
                json!({
                    "reply": review.state,
                    "reminder": followup::reminder(due_at, now, review.state, candidates.len(), covered),
                    "admissibleDeadline": followup::is_future_deadline(proposed_due_at, now)
                })
            }
            Case::Receipt { intended, accepted, rejected, details } => json!({
                "retry": receipts::retry(&intended, &accepted, &rejected),
                "summary": receipts::summary(&accepted, &rejected, &details)
            }),
            Case::Notify { gate, arrivals, batch, flush_at, supported, preview } => json!({
                "reserved": notifications::reserve(&arrivals, &gate),
                "notice": notifications::summarize(&batch, flush_at, gate.enabled, supported, &preview)
            }),
            Case::Recipients { rows, query, locale } => json!(recipients::suggest(&rows, &query, &locale)?),
        })
    }).collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    serde_json::to_writer(io::stdout().lock(), &results)?;
    Ok(())
}
