#![forbid(unsafe_code)]

use morrow_mail_rules::{drafts, imap, queue, vacation, Error, Reply, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, Read};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Request {
    Imap {
        rules: Value,
        messages: Value,
    },
    Matches {
        rule: Value,
        message: Value,
    },
    Vacation {
        provider: String,
        body: Value,
        now: i64,
    },
    Sieve {
        body: Value,
        extensions: Vec<String>,
        now: i64,
    },
    Draft {
        account_id: String,
        submission: Value,
    },
    Queue {
        commands: Vec<Value>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Command {
    Insert {
        row: queue::Snapshot,
    },
    Enqueue {
        request: queue::Enqueue,
    },
    Get {
        id: String,
    },
    Due {
        now: i64,
    },
    Claim {
        id: String,
        now: i64,
        message_id: String,
    },
    Accept {
        id: String,
        attempt: u64,
        message_id: String,
        receipt: Option<queue::Receipt>,
    },
    Fail {
        id: String,
        attempt: u64,
        failure: queue::Failure,
        message: String,
        receipt: Option<queue::Receipt>,
    },
    Recover,
    SetSendAt {
        id: String,
        send_at: i64,
    },
    Cancel {
        id: String,
    },
}

fn value(data: impl Serialize) -> Result<Value> {
    serde_json::to_value(data)
        .map_err(|_| Error::new("invalid", "That mail-rules result cannot be encoded."))
}

fn transition(queue: &mut queue::Queue, command: Value) -> Result<Value> {
    let command = serde_json::from_value(command)
        .map_err(|_| Error::new("invalid", "That scheduled-send request is not valid."))?;
    match command {
        Command::Insert { row } => value(queue.insert(row)?),
        Command::Enqueue { request } => value(queue.enqueue(request)?),
        Command::Get { id } => value(queue.get(&id)),
        Command::Due { now } => value(queue.due(now)),
        Command::Claim {
            id,
            now,
            message_id,
        } => value(queue.claim(&id, now, &message_id)?),
        Command::Accept {
            id,
            attempt,
            message_id,
            receipt,
        } => value(queue.accept(&id, attempt, &message_id, receipt.as_ref())?),
        Command::Fail {
            id,
            attempt,
            failure,
            message,
            receipt,
        } => value(queue.fail(&id, attempt, failure, &message, receipt.as_ref())?),
        Command::Recover => {
            queue.recover();
            Ok(Value::Null)
        }
        Command::SetSendAt { id, send_at } => value(queue.set_send_at(&id, send_at)),
        Command::Cancel { id } => value(queue.cancel(&id)?),
    }
}

fn execute(raw: Value) -> Result<Value> {
    let request = serde_json::from_value(raw)
        .map_err(|_| Error::new("invalid", "That mail-rules request is not valid."))?;
    match request {
        Request::Imap { rules, messages } => value(imap::plan_imap(&rules, &messages)),
        Request::Matches { rule, message } => value(imap::matches(&rule, &message)),
        Request::Vacation {
            provider,
            body,
            now,
        } => vacation::build_payload(&provider, &body, now),
        Request::Sieve {
            body,
            extensions,
            now,
        } => value(vacation::build_sieve(&body, &extensions, now)?),
        Request::Draft {
            account_id,
            submission,
        } => {
            let normalized = drafts::normalize_submission(&submission)?;
            value(
                json!({"contentHash": normalized.content_hash(&account_id), "submission": normalized}),
            )
        }
        Request::Queue { commands } => {
            let mut queue = queue::Queue::default();
            value(
                commands
                    .into_iter()
                    .map(|command| Reply::from(transition(&mut queue, command)))
                    .collect::<Vec<_>>(),
            )
        }
    }
}

fn main() -> io::Result<()> {
    const MAX_INPUT: u64 = 4 * 1024 * 1024;
    let mut input = Vec::new();
    io::stdin().take(MAX_INPUT + 1).read_to_end(&mut input)?;
    let reply = if input.len() as u64 > MAX_INPUT {
        Reply::from(Err(Error::new(
            "invalid",
            "That mail-rules request is too large.",
        )))
    } else {
        match serde_json::from_slice::<Vec<Value>>(&input) {
            Ok(requests) => Reply::from(Ok(requests
                .into_iter()
                .map(|request| Reply::from(execute(request)))
                .collect())),
            Err(_) => Reply::from(Err(Error::new(
                "invalid",
                "That mail-rules request is not valid.",
            ))),
        }
    };
    let reply: Reply<Vec<Reply<Value>>> = reply;
    serde_json::to_writer(io::stdout().lock(), &reply)?;
    Ok(())
}
