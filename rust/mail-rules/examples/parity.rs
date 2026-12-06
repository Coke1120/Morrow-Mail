#![forbid(unsafe_code)]

use morrow_mail_rules::{confirmed_writes, drafts, imap, queue, vacation, Error, Reply, Result};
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

fn run_sec07_loopback() -> io::Result<()> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Ports {
        gmail_ok_port: u16,
        gmail_drop_port: u16,
        graph_202_port: u16,
        smtp_ok_port: u16,
        smtp_drop_port: u16,
        imap_ok_port: u16,
        imap_drop_port: u16,
        sieve_ok_port: u16,
        sieve_conflict_port: u16,
    }
    let mut raw = String::new();
    io::stdin().read_to_string(&mut raw)?;
    let ports: Ports = serde_json::from_str(&raw).map_err(io::Error::other)?;

    let mut journal = confirmed_writes::IntentJournal::default();
    let gmail_intent = journal
        .prepare_and_log("req-gmail-1", "acct-1", "gmail.send", b"payload-1")
        .map_err(|e| io::Error::other(e.message))?;
    let gmail_decoded = confirmed_writes::IntentRecord::decode_morrowj1(&journal.frames()[0])
        .map_err(|e| io::Error::other(e.message))?;
    assert_eq!(gmail_decoded, gmail_intent);

    let gmail_ok =
        confirmed_writes::execute_http_write_loopback(&confirmed_writes::LoopbackHttpWrite {
            provider: confirmed_writes::WriteProvider::Gmail,
            port: ports.gmail_ok_port,
            method: "POST",
            path: "/gmail/v1/users/me/messages/send",
            body: "{\"raw\":\"abc\"}",
            allow_empty_202_or_204: false,
        });
    let gmail_drop =
        confirmed_writes::execute_http_write_loopback(&confirmed_writes::LoopbackHttpWrite {
            provider: confirmed_writes::WriteProvider::Gmail,
            port: ports.gmail_drop_port,
            method: "POST",
            path: "/gmail/v1/users/me/messages/send",
            body: "{\"raw\":\"drop\"}",
            allow_empty_202_or_204: false,
        });
    journal
        .prepare_and_log("req-drop-1", "acct-1", "gmail.send", b"drop")
        .map_err(|e| io::Error::other(e.message))?;
    journal
        .record_outcome(
            "req-drop-1",
            gmail_drop.state,
            gmail_drop.receipt_id.clone(),
        )
        .map_err(|e| io::Error::other(e.message))?;
    let quarantine_err = journal
        .prepare_and_log("req-drop-1", "acct-1", "gmail.send", b"drop")
        .unwrap_err();
    let quarantine_reissue_err = journal
        .prepare_and_log("req-drop-new-id", "acct-1", "gmail.send", b"drop")
        .unwrap_err();
    assert_eq!(quarantine_reissue_err.code, "unknown_mutation_quarantined");

    let graph_ok =
        confirmed_writes::execute_http_write_loopback(&confirmed_writes::LoopbackHttpWrite {
            provider: confirmed_writes::WriteProvider::MicrosoftGraph,
            port: ports.graph_202_port,
            method: "POST",
            path: "/v1.0/me/sendMail",
            body: "{\"message\":{}}",
            allow_empty_202_or_204: true,
        });

    let smtp_ok =
        confirmed_writes::execute_smtp_write_loopback(&confirmed_writes::SmtpWriteRequest {
            port: ports.smtp_ok_port,
            from: "a@example.test",
            to: "b@example.test",
            auth_plain_base64: "AHVzZXIAcGFzcw==",
            raw_rfc5322: "Subject: Hi\r\n\r\nBody",
        });
    let smtp_drop =
        confirmed_writes::execute_smtp_write_loopback(&confirmed_writes::SmtpWriteRequest {
            port: ports.smtp_drop_port,
            from: "a@example.test",
            to: "b@example.test",
            auth_plain_base64: "AHVzZXIAcGFzcw==",
            raw_rfc5322: "Subject: Hi\r\n\r\nBody",
        });

    let imap_ok =
        confirmed_writes::execute_imap_write_loopback(&confirmed_writes::ImapWriteRequest {
            port: ports.imap_ok_port,
            username: "u",
            secret: "s",
            command: "APPEND Sent",
            literal_bytes: Some(b"hello"),
        });
    let imap_drop =
        confirmed_writes::execute_imap_write_loopback(&confirmed_writes::ImapWriteRequest {
            port: ports.imap_drop_port,
            username: "u",
            secret: "s",
            command: "APPEND Sent",
            literal_bytes: Some(b"hello"),
        });

    let sieve_ok = confirmed_writes::apply_managesieve_vacation_loopback(
        &confirmed_writes::ManageSievePutRequest {
            port: ports.sieve_ok_port,
            allow_loopback_test_port: true,
            auth_plain_base64: "AHUAcw==",
            script_body: "require [\"vacation\"];\nvacation \"Out\";",
            activate: true,
        },
        Ok,
    )
    .map_err(|e| io::Error::other(e.message))?;
    let sieve_conflict = confirmed_writes::apply_managesieve_vacation_loopback(
        &confirmed_writes::ManageSievePutRequest {
            port: ports.sieve_conflict_port,
            allow_loopback_test_port: true,
            auth_plain_base64: "AHUAcw==",
            script_body: "require [\"vacation\"];\nvacation \"Out\";",
            activate: true,
        },
        Ok,
    )
    .unwrap_err();

    serde_json::to_writer(
        io::stdout().lock(),
        &json!({
            "gmailOk": gmail_ok,
            "gmailDrop": gmail_drop,
            "quarantineCode": quarantine_err.code,
            "graphOk": graph_ok,
            "smtpOk": smtp_ok,
            "smtpDrop": smtp_drop,
            "imapOk": imap_ok,
            "imapDrop": imap_drop,
            "sieveOk": sieve_ok,
            "sieveConflictCode": sieve_conflict.code,
            "sieveConflictStatus": sieve_conflict.status,
        }),
    )?;
    Ok(())
}

fn main() -> io::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--sec07-loopback") {
        return run_sec07_loopback();
    }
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
