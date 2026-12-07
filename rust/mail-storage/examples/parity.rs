#![forbid(unsafe_code)]

use morrow_mail_storage::{Command, Result, Storage, Value};
use std::path::Path;

const ROWS: i64 = 10_000;

fn row(id: i64) -> Vec<Value> {
    vec![
        Value::Integer(id),
        Value::Text(format!("主旨 {id} 📬 \\uD800 �")),
        Value::Blob(vec![0, (id % 256) as u8, 255]),
        Value::Blob(Vec::new()),
        Value::Real(id as f64 + 0.125),
        Value::Null,
    ]
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    let mut storage = Storage::open(Path::new(&args[2]))?;
    match args[1].to_str() {
        Some("write") => {
            for start in (1..=ROWS).step_by(100) {
                storage.transact(&[Command {
                    sql: "INSERT INTO fixture VALUES (?, ?, ?, ?, ?, ?)".into(),
                    bindings: (start..start + 100).map(row).collect(),
                }])?;
            }
            assert_eq!(storage.sequence(), 100);
            // Simulate a crash after acknowledgement without running destructors.
            std::process::exit(0);
        }
        Some("verify") => {
            assert_eq!(storage.sequence(), 100);
            let count: i64 = storage.query_row("SELECT count(*) FROM fixture", [], |r| r.get(0))?;
            assert_eq!(count, ROWS);
            for id in 1..=ROWS {
                let actual =
                    storage.query_row("SELECT * FROM fixture WHERE id = ?", [id], |r| {
                        (0..6)
                            .map(|column| r.get::<_, Value>(column))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })?;
                assert_eq!(actual, row(id));
            }
        }
        Some("hold") => {
            use std::io::Read;
            println!("locked");
            std::io::stdin().read_exact(&mut [0])?;
        }
        _ => panic!("unknown parity fixture operation"),
    }
    Ok(())
}
