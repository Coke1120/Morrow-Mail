use rusqlite::{Connection, TransactionBehavior};
use std::error::Error;
use std::time::{Duration, Instant};

const BATCH_IDS: i64 = 64;
pub(crate) const SLICE: Duration = Duration::from_millis(8);
// SQLite's default trim only removes spaces. Use the same set as JS String.trim().
const BODY_SPACE: &str = "char(9,10,11,12,13,32,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288,65279)";

fn has_body(prefix: &str) -> String {
    format!(
        "(COALESCE(trim({prefix}html_body, {BODY_SPACE}), '') != ''
        OR COALESCE(trim({prefix}text_body, {BODY_SPACE}), '') != '')"
    )
}

pub(crate) fn migrate(db: &mut Connection) -> rusqlite::Result<()> {
    let migration = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_column: bool = migration.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('messages') WHERE name = 'has_body')",
        [],
        |row| row.get(0),
    )?;
    if !has_column {
        migration.execute("ALTER TABLE messages ADD COLUMN has_body INTEGER", [])?;
    }
    migration.execute(
        "CREATE INDEX IF NOT EXISTS messages_body_metadata_pending ON messages(id) WHERE has_body IS NULL",
        [],
    )?;
    let expression = has_body("NEW.");
    for (name, event) in [
        ("insert", "INSERT"),
        ("update", "UPDATE OF html_body, text_body"),
    ] {
        migration.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS message_body_metadata_{name} AFTER {event} ON messages
             BEGIN UPDATE messages SET has_body = {expression} WHERE id = NEW.id; END;"
        ))?;
    }
    migration.commit()
}

pub(crate) fn backfill_batch(
    db: &mut Connection,
    slice: Duration,
    before_commit: impl FnOnce(&Connection, usize) -> Result<(), Box<dyn Error>>,
) -> Result<usize, Box<dyn Error>> {
    let ids = {
        let mut pending = db
            .prepare_cached("SELECT id FROM messages WHERE has_body IS NULL ORDER BY id LIMIT ?")?;
        let rows = pending.query_map([BATCH_IDS], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if ids.is_empty() {
        return Ok(0);
    }

    let batch = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let began = Instant::now();
    let mut changed = 0;
    {
        let mut update = batch.prepare_cached(&format!(
            "UPDATE messages SET has_body = {} WHERE id = ? AND has_body IS NULL",
            has_body("")
        ))?;
        for id in ids {
            changed += update.execute([id])?;
            if began.elapsed() >= slice {
                break;
            }
        }
    }
    before_commit(&batch, changed)?;
    batch.commit()?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_slice_still_updates_one_pending_id_in_order() -> Result<(), Box<dyn Error>> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE messages(id TEXT PRIMARY KEY, html_body TEXT, text_body TEXT);
             INSERT INTO messages VALUES ('c', '', NULL), ('b', NULL, 'body'), ('a', 'body', NULL);",
        )?;
        migrate(&mut db)?;
        db.execute("UPDATE messages SET has_body = 0 WHERE id = 'a'", [])?;

        let changed = backfill_batch(&mut db, Duration::ZERO, |db, changed| {
            assert!(!db.is_autocommit());
            assert_eq!(changed, 1);
            Ok(())
        })?;
        assert_eq!(changed, 1);
        let mut values = db.prepare("SELECT has_body FROM messages ORDER BY id")?;
        let rows = values.query_map([], |row| row.get::<_, Option<i64>>(0))?;
        assert_eq!(
            rows.collect::<rusqlite::Result<Vec<_>>>()?,
            [Some(0), Some(1), None]
        );
        Ok(())
    }
}
