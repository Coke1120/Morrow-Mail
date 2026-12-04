use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use std::io::{self, Write};
use std::time::Duration;

#[derive(Serialize)]
struct FolderRow {
    id: String,
    name: String,
    parent_id: Option<String>,
    system: i64,
    total: i64,
    unread: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os().nth(1).ok_or("missing archive path")?;
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::ZERO)?;
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    connection.pragma_update(None, "trusted_schema", false)?;

    // Keep the grouping and SQLite collation in sync with host/mail/local-folders.js.
    let mut statement = connection.prepare(
        "SELECT f.id, f.name, f.parent_id, f.system, COUNT(m.id), COALESCE(SUM(m.unread),0)
         FROM folders f LEFT JOIN messages m ON m.folder_id=f.id
         GROUP BY f.id ORDER BY f.system DESC,f.name COLLATE NOCASE",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(FolderRow {
            id: row.get(0)?,
            name: row.get(1)?,
            parent_id: row.get(2)?,
            system: row.get(3)?,
            total: row.get(4)?,
            unread: row.get(5)?,
        })
    })?;

    let mut output = io::BufWriter::new(io::stdout().lock());
    output.write_all(b"[")?;
    for (index, row) in rows.enumerate() {
        if index > 0 {
            output.write_all(b",")?;
        }
        serde_json::to_writer(&mut output, &row?)?;
    }
    output.write_all(b"]")?;
    output.flush()?;
    Ok(())
}
