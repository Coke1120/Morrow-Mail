#![forbid(unsafe_code)]

use rusqlite::types::ValueRef;
use rusqlite::{params_from_iter, Connection, OpenFlags, ToSql};
use serde::Deserialize;
use std::io::{self, Read, Write};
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

struct BoundedOutput<W> {
    writer: W,
    remaining: usize,
}

impl<W: Write> Write for BoundedOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::other("message reply exceeds 4 MiB"));
        }
        let written = self.writer.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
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

    // SQL is built by the host mail database. The renderer supplies only bound values.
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
    let mut output = BoundedOutput {
        writer: Vec::new(),
        remaining: 4 * 1024 * 1024,
    };
    output.write_all(b"[")?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        if count == 2048 {
            return Err("message reply exceeds 2048 rows".into());
        }
        if count != 0 {
            output.write_all(b",")?;
        }
        output.write_all(b"[")?;
        for column in 0..columns {
            if column != 0 {
                output.write_all(b",")?;
            }
            match row.get_ref(column)? {
                ValueRef::Null => output.write_all(b"null")?,
                ValueRef::Integer(value) => serde_json::to_writer(&mut output, &value)?,
                ValueRef::Real(value) if value.is_finite() => {
                    serde_json::to_writer(&mut output, &value)?
                }
                ValueRef::Text(value) => {
                    serde_json::to_writer(&mut output, std::str::from_utf8(value)?)?
                }
                _ => return Err("unsupported message value".into()),
            }
        }
        output.write_all(b"]")?;
        count += 1;
    }
    output.write_all(b"]")?;
    drop(rows);
    drop(statement);
    drop(connection);
    io::stdout().lock().write_all(&output.writer)?;
    Ok(())
}
