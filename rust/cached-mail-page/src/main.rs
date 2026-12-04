#![forbid(unsafe_code)]

use rusqlite::types::ValueRef;
use rusqlite::{params_from_iter, Connection, OpenFlags, ToSql};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, Read};
use std::time::Duration;

#[derive(Deserialize)]
#[serde(untagged)]
enum Binding {
    Text(String),
    Integer(i64),
}

#[derive(Deserialize)]
struct Request {
    sql: String,
    bindings: Vec<Binding>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("missing working database path")?;
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::ZERO)?;
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    connection.pragma_update(None, "trusted_schema", false)?;

    // SQL is built by the host's cached-list selector. The renderer supplies only bound values.
    let request: Request = serde_json::from_reader(io::stdin().lock().take(16 * 1024))?;
    let mut statement = connection.prepare(&request.sql)?;
    if !statement.readonly() {
        return Err("expected a read-only statement".into());
    }
    let columns = statement.column_count();
    let bindings = request.bindings.iter().map(|binding| -> &dyn ToSql {
        match binding {
            Binding::Text(text) => text,
            Binding::Integer(number) => number,
        }
    });
    let mut rows = statement.query(params_from_iter(bindings))?;
    let mut page = Vec::new();
    while let Some(row) = rows.next()? {
        let mut values = Vec::with_capacity(columns);
        for column in 0..columns {
            values.push(match row.get_ref(column)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) if value.is_finite() => json!(value),
                ValueRef::Text(value) => json!(std::str::from_utf8(value)?),
                _ => return Err("unsupported message metadata value".into()),
            });
        }
        page.push(values);
    }
    drop(rows);
    drop(statement);
    drop(connection);
    serde_json::to_writer(io::stdout().lock(), &page)?;
    Ok(())
}
