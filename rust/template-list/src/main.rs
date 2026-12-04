#![forbid(unsafe_code)]

use rusqlite::{Connection, MAIN_DB};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    error::Error,
    io::{self, Read},
    time::Duration,
};

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_DATABASE_BYTES: usize = 8 * 1024 * 1024;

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

fn read_development_snapshot(mut input: &[u8]) -> Result<Snapshot, Box<dyn Error>> {
    let separator = input
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or("missing mailbox")?;
    let account: Option<String> = serde_json::from_slice(&input[..separator])?;
    input = &input[separator + 1..];
    // SQLite never receives a database path or access to a journal.
    if input.len() > MAX_DATABASE_BYTES || input.get(18..20) != Some(&[1, 1]) {
        return Err("expected a standalone development SQLite snapshot".into());
    }
    let mut db = Connection::open_in_memory()?;
    db.deserialize_read_exact(MAIN_DB, input, input.len(), true)?;
    db.busy_timeout(Duration::ZERO)?;
    db.pragma_update(None, "temp_store", "MEMORY")?;
    db.pragma_update(None, "trusted_schema", false)?;
    let mut snapshot = Snapshot {
        ready: true,
        rows: None,
    };
    let Some(account) = account.filter(|id| id.encode_utf16().count() <= 256) else {
        return Ok(snapshot);
    };
    let known = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id COLLATE BINARY = ?1)",
        [&account],
        |row| row.get::<_, bool>(0),
    )?;
    if known {
        let mut statement = db.prepare(
            "SELECT id, name, subject, html_body FROM mail_templates
             WHERE account_id COLLATE BINARY = ?1 ORDER BY name COLLATE NOCASE, id",
        )?;
        let rows = statement.query_map([&account], |row| {
            Ok(Template {
                id: row.get(0)?,
                name: row.get(1)?,
                subject: row.get(2)?,
                html_body: row.get(3)?,
            })
        })?;
        snapshot.rows = Some(rows.collect::<rusqlite::Result<_>>()?);
    }
    Ok(snapshot)
}

fn main() -> Result<(), Box<dyn Error>> {
    let sqlite = std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--dev-snapshot-stdin");
    let limit = if sqlite {
        MAX_DATABASE_BYTES + 4096
    } else {
        MAX_BYTES
    };
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take((limit + 1) as u64)
        .read_to_end(&mut input)?;
    if input.len() > limit {
        return Err("template list request is too large".into());
    }

    let snapshot: Snapshot = if sqlite {
        read_development_snapshot(&input)?
    } else {
        serde_json::from_slice(&input)?
    };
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
