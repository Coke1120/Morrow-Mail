use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::{self, Read};

const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Deserialize)]
struct Snapshot {
    ready: bool,
    rows: Option<Vec<Template>>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Template {
    id: String,
    name: String,
    subject: String,
    html_body: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut input)?;
    if input.len() > MAX_BYTES {
        return Err("template list request is too large".into());
    }

    let snapshot: Snapshot = serde_json::from_slice(&input)?;
    let (code, message) = match (snapshot.ready, snapshot.rows) {
        (false, None) => (
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        ),
        (true, None) => (
            "template_mailbox",
            "Choose a connected mailbox for templates.",
        ),
        (true, Some(rows)) => {
            serde_json::to_writer(
                io::stdout().lock(),
                &json!({ "success": true, "data": rows }),
            )?;
            return Ok(());
        }
        _ => return Err("invalid template list request".into()),
    };
    serde_json::to_writer(
        io::stdout().lock(),
        &json!({ "success": false, "error": { "code": code, "message": message, "status": 0, "retryable": false } }),
    )?;
    Ok(())
}
