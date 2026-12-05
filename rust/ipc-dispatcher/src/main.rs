#![forbid(unsafe_code)]

use morrow_ipc_dispatcher::{normalize_error, route, Operation, Payload, Window};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

#[derive(Deserialize)]
#[serde(tag = "request", rename_all = "camelCase", deny_unknown_fields)]
enum Command {
    Route {
        window: Window,
        operation: Operation,
        channel: String,
        payload: Payload,
    },
    NormalizeError {
        error: Value,
    },
}

fn main() -> io::Result<()> {
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let reply = match serde_json::from_str(&line?) {
            Ok(Command::Route {
                window,
                operation,
                channel,
                payload,
            }) => match route(window, operation, &channel, payload) {
                Ok(owner) => json!({ "owner": owner }),
                Err(error) => json!({ "rejection": error }),
            },
            Ok(Command::NormalizeError { error }) => json!(normalize_error(&error)),
            Err(_) => json!({ "rejection": "invalidPayload" }),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}
