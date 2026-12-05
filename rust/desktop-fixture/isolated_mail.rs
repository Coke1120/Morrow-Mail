use super::cached_mail;
use crate::dev_profile;
use rusqlite::{params, Connection, MAIN_DB};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const DB: &str = "mail.sqlite";
const PENDING: &str =
    "Cannot open the mail snapshot. The mail journal needs replay before the mailbox can be read.";
const UNSAFE: &str = "Cannot open the mail snapshot. Use a stable, checkpointed synthetic mailbox in the temporary profile.";

pub(super) struct IsolatedMail {
    directory: Option<PathBuf>,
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
            directory: Some(directory),
            snapshot,
        }
    }

    pub(super) fn from_writer(mut input: impl Read, mut receipt: impl Write) -> io::Result<Self> {
        const MAX_PACKET: usize = 8 * 1024 * 1024;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid synthetic writer snapshot",
            )
        };
        let mut length = [0; 4];
        input.read_exact(&mut length)?;
        let length = u32::from_le_bytes(length) as usize;
        if !(1..=MAX_PACKET).contains(&length) {
            return Err(invalid());
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body)?;
        let packet: WriterPacket = serde_json::from_slice(&body).map_err(|_| invalid())?;
        let snapshot = packet.into_snapshot().map_err(|_| invalid())?;
        receipt.write_all(b"Snapshot prepared\n")?;
        receipt.flush()?;
        // EOF before commit means cancelled. Extra bytes also invalidate the frame.
        let mut commit = [0; 2];
        if input.read(&mut commit[..1])? != 1 || commit[0] != 1 || input.read(&mut commit)? != 0 {
            return Err(invalid());
        }
        Ok(Self {
            directory: None,
            snapshot: Ok(snapshot),
        })
    }

    pub(super) fn invoke(&self, channel: &str, payload: &Value) -> Result<Value, &'static str> {
        let original = self.snapshot.as_ref().map_err(|message| *message)?;
        if let Some(directory) = &self.directory {
            let current = read(directory)?;
            if original != &current || current != read(directory)? {
                return Err(UNSAFE);
            }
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WriterPacket {
    version: u32,
    generation: String,
    sequence: i64,
    account_id: String,
    folder_path: String,
    name: String,
    rows: Vec<WriterRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriterRow {
    id: String,
    subject: String,
    from_addr: String,
    from_display_name: Option<String>,
    date_iso: String,
    list_sort_ts: i64,
    unread: u8,
    text_body: Option<String>,
}

impl WriterPacket {
    fn into_snapshot(self) -> rusqlite::Result<Vec<u8>> {
        let generation = self.generation.as_bytes();
        if self.version != 1
            || !(0..=9_007_199_254_740_991).contains(&self.sequence)
            || generation.len() != 36
            || !generation.iter().enumerate().all(|(i, byte)| {
                if [8, 13, 18, 23].contains(&i) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
            || !(1..=64).contains(&self.account_id.len())
            || !self
                .account_id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || self.folder_path != "INBOX"
            || self.name.is_empty()
            || self.name.len() > 256
            || self.rows.len() > 256
        {
            return Err(rusqlite::Error::InvalidQuery);
        }

        let mut db = Connection::open_in_memory()?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE accounts (id TEXT, email TEXT);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT,
               subject TEXT, from_addr TEXT, from_display_name TEXT, date_iso TEXT,
               list_sort_ts INTEGER, unread INTEGER, has_body INTEGER, body_complete INTEGER, text_body TEXT);",
        )?;
        tx.execute(
            "INSERT INTO accounts VALUES (?1, ?1 || '@example.invalid')",
            [&self.account_id],
        )?;
        tx.execute(
            "INSERT INTO folders VALUES (?1, 'INBOX', ?2, 'inbox')",
            [&self.account_id, &self.name],
        )?;
        tx.execute(
            "INSERT INTO morrow_storage VALUES (1, ?1, ?2)",
            params![self.generation, self.sequence],
        )?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO messages VALUES
                (?1, ?2, 'INBOX', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
            )?;
            for row in self.rows {
                if row.id.is_empty() || row.unread > 1 {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                insert.execute(params![
                    row.id,
                    self.account_id,
                    row.subject,
                    row.from_addr,
                    row.from_display_name,
                    row.date_iso,
                    row.list_sort_ts,
                    row.unread,
                    row.text_body.is_some(),
                    row.text_body
                ])?;
            }
        }
        tx.commit()?;
        let data = db.serialize(MAIN_DB)?;
        Ok(data.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn writer_requires_a_complete_scoped_packet_and_commit() {
        let packet = json!({
            "version": 1, "generation": "01234567-89ab-cdef-0123-456789abcdef",
            "sequence": 7, "accountId": "synthetic", "folderPath": "INBOX", "name": "Inbox", "rows": [],
        });
        let read = |packet: &Value, tail: &[u8]| {
            let body = serde_json::to_vec(packet).unwrap();
            let mut input = (body.len() as u32).to_le_bytes().to_vec();
            input.extend(body);
            input.extend(tail);
            let mut receipt = Vec::new();
            let result = IsolatedMail::from_writer(input.as_slice(), &mut receipt);
            (result, receipt)
        };
        let (mail, receipt) = read(&packet, &[1]);
        assert_eq!(receipt, b"Snapshot prepared\n");
        assert_eq!(
            mail.unwrap()
                .invoke("mail:listAccounts", &Value::Null)
                .unwrap()[0]["id"],
            "synthetic"
        );

        for tail in [&[][..], &[0], &[1, 1]] {
            let (mail, receipt) = read(&packet, tail);
            assert!(mail.is_err());
            assert_eq!(receipt, b"Snapshot prepared\n");
        }
        let mut other = packet;
        other["folderPath"] = json!("Archive");
        let (mail, receipt) = read(&other, &[1]);
        assert!(mail.is_err());
        assert!(receipt.is_empty());
        assert!(IsolatedMail::from_writer(&[255; 4][..], io::sink()).is_err());
    }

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
