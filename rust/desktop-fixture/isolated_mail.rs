use super::cached_mail;
use crate::dev_profile;
use serde_json::{json, Value};
use std::{
    io,
    path::{Path, PathBuf},
};

const DB: &str = "mail.sqlite";
const PENDING: &str =
    "Cannot open the mail snapshot. The mail journal needs replay before the mailbox can be read.";
const UNSAFE: &str = "Cannot open the mail snapshot. Use a stable, checkpointed synthetic mailbox in the temporary profile.";

pub(super) struct IsolatedMail {
    directory: PathBuf,
    snapshot: Result<Vec<u8>, &'static str>,
}

fn check_sidecars(directory: &Path) -> Result<(), &'static str> {
    for (suffix, journal) in [
        (".journal", true),
        (".journal.pending", true),
        (".live", false),
        (".tmp", false),
        ("-journal", false),
        ("-wal", false),
        ("-shm", false),
    ] {
        match dev_profile::open_profile_file(directory, &format!("{DB}{suffix}")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(file) if journal && file.metadata().map_err(|_| UNSAFE)?.len() == 0 => {}
            Ok(_) if journal => return Err(PENDING),
            _ => return Err(UNSAFE),
        }
    }
    Ok(())
}

fn read(directory: &Path) -> Result<Vec<u8>, &'static str> {
    check_sidecars(directory)?;
    let snapshot = dev_profile::read_sqlite_snapshot(directory, DB)
        .map_err(|_| UNSAFE)?
        .ok_or(UNSAFE)?;
    check_sidecars(directory)?;
    Ok(snapshot)
}

impl IsolatedMail {
    pub(super) fn new(directory: PathBuf) -> Self {
        let snapshot = read(&directory);
        Self {
            directory,
            snapshot,
        }
    }

    pub(super) fn invoke(&self, channel: &str, payload: &Value) -> Result<Value, &'static str> {
        let original = self.snapshot.as_ref().map_err(|message| *message)?;
        let current = read(&self.directory)?;
        if original != &current || current != read(&self.directory)? {
            return Err(UNSAFE);
        }
        let db = cached_mail::open_snapshot(original).map_err(|_| UNSAFE)?;
        let valid: bool = db.query_row(
            "SELECT (SELECT count(*) FROM pragma_table_list WHERE schema = 'main'
                      AND type = 'table' AND name IN ('accounts','folders','messages','morrow_storage')) = 4
                    AND EXISTS (SELECT 1 FROM main.morrow_storage
                                WHERE id = 1 AND typeof(sequence) = 'integer' AND sequence >= 0 AND length(generation) = 36)",
            [], |row| row.get(0),
        ).map_err(|_| UNSAFE)?;
        if !valid {
            return Err(UNSAFE);
        }
        let mut query = db
            .prepare(
                "SELECT a.id, a.email, f.name FROM main.accounts a JOIN main.folders f
               ON f.account_id COLLATE BINARY = a.id
             WHERE f.path COLLATE BINARY = 'INBOX' AND f.well_known COLLATE BINARY = 'inbox'
               AND a.email COLLATE BINARY = a.id || '@example.invalid' ORDER BY a.id",
            )
            .map_err(|_| UNSAFE)?;
        let accounts = query.query_map([], |row| Ok(json!({
            "id": row.get::<_, String>(0)?,
            "email": row.get::<_, String>(1)?,
            "profile": "custom",
            "folders": { "primary": [{ "id": "INBOX", "name": row.get::<_, String>(2)?, "wellKnownName": "inbox" }] }
        }))).map_err(|_| UNSAFE)?.collect::<rusqlite::Result<Vec<_>>>().map_err(|_| UNSAFE)?;
        if accounts.is_empty() {
            return Err(UNSAFE);
        }
        if channel == "mail:listAccounts" {
            return Ok(json!(accounts));
        }
        let account = payload["accountId"]
            .as_str()
            .ok_or("Unknown synthetic mailbox")?;
        if !accounts.iter().any(|entry| entry["id"] == account) {
            return Err("Unknown synthetic mailbox");
        }
        if channel == "mail:listFromCache" {
            if payload["folderId"] != "INBOX" {
                return Err("Unknown synthetic folder");
            }
            return cached_mail::page(original, payload);
        }
        let id = payload["emailId"]
            .as_str()
            .ok_or("Unknown synthetic message")?;
        cached_mail::body(original, account, id, false, true)
            .map_err(|_| UNSAFE)?
            .ok_or("The message body is unavailable in this snapshot.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn checks_both_journals_without_consuming_the_checkpoint() -> io::Result<()> {
        let profile = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()?;
        let dir = profile.path();
        fs::write(dir.join(DB), b"checkpoint")?;
        assert_eq!(read(dir), Ok(b"checkpoint".to_vec()));
        let mail = IsolatedMail::new(dir.to_owned());
        for suffix in [".journal", ".journal.pending"] {
            let journal = dir.join(format!("{DB}{suffix}"));
            fs::write(&journal, b"pending")?;
            assert_eq!(mail.invoke("mail:listAccounts", &Value::Null), Err(PENDING));
            assert_eq!(fs::read(&journal)?, b"pending");
            fs::remove_file(journal)?;
        }
        assert_eq!(fs::read(dir.join(DB))?, b"checkpoint");
        fs::write(dir.join(DB), b"replaced checkpoint")?;
        assert_eq!(mail.invoke("mail:listAccounts", &Value::Null), Err(UNSAFE));
        Ok(())
    }
}
