use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

const ACCOUNT_ID: &str = "__morrow_local__";
const ARCHIVE: &str = "local-folders.sqlite";
const MAX_SNAPSHOT_SIZE: u64 = 8 * 1024 * 1024;
const OPEN_ERROR: &str = "The development Local Folders archive could not be opened.";
const PATH_ERROR: &str = "Expected a standalone archive inside the development profile.";

#[derive(Deserialize)]
struct Folder {
    id: String,
    name: String,
    parent_id: Option<String>,
    system: i64,
    total: u64,
    unread: u64,
}

fn failure(code: &str, message: &str) -> Value {
    json!({ "success": false, "error": { "code": code, "message": message, "status": 0, "retryable": false } })
}

pub fn list(
    open_profile_file: impl Fn(&str) -> io::Result<File>,
    helper: &Path,
    payload: Option<Value>,
) -> Value {
    if let Some(account) = payload
        .as_ref()
        .and_then(|payload| payload.get("accountId"))
    {
        if !account.is_null() && account != "" && account != ACCOUNT_ID {
            return failure(
                "email-gone",
                "That local message does not belong to this mailbox.",
            );
        }
    }
    match read(open_profile_file, helper) {
        Ok(data) => json!({ "success": true, "data": data }),
        Err(message) => failure("local_archive", message),
    }
}

fn read(
    open_profile_file: impl Fn(&str) -> io::Result<File>,
    helper: &Path,
) -> Result<Value, &'static str> {
    let file = match open_profile_file(ARCHIVE) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Value::Null),
        Err(_) => return Err(PATH_ERROR),
    };
    for name in [
        "local-folders.sqlite-journal",
        "local-folders.sqlite-wal",
        "local-folders.sqlite-shm",
    ] {
        match open_profile_file(name) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => return Err(PATH_ERROR),
        }
    }

    // shortcut: small, stationary development snapshots only, use bounded async I/O for live archives.
    let mut snapshot = Vec::new();
    file.take(MAX_SNAPSHOT_SIZE + 1)
        .read_to_end(&mut snapshot)
        .map_err(|_| OPEN_ERROR)?;
    if snapshot.len() as u64 > MAX_SNAPSHOT_SIZE {
        return Err(OPEN_ERROR);
    }
    let mut command = Command::new(helper);
    command
        .arg("--dev-snapshot-stdin")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let mut child = command.spawn().map_err(|_| OPEN_ERROR)?;
    let sent = child
        .stdin
        .take()
        .expect("piped snapshot stdin")
        .write_all(&snapshot);
    let output = child.wait_with_output().map_err(|_| OPEN_ERROR)?;
    if sent.is_err() || !output.status.success() {
        return Err(OPEN_ERROR);
    }
    let rows: Vec<Folder> = serde_json::from_slice(&output.stdout).map_err(|_| OPEN_ERROR)?;
    let folders: Vec<_> = rows.into_iter().map(|folder| {
        let role = match folder.id.as_str() {
            "local-folder:archive" => Some("archive"),
            "local-folder:trash" => Some("deleteditems"),
            _ => None,
        };
        json!({
            "id": folder.id, "name": folder.name, "parentId": folder.parent_id, "wellKnownName": role,
            "type": "local", "system": folder.system != 0, "totalCount": folder.total,
            "unreadCount": folder.unread, "syncs": false,
            "emptyCopy": "No messages in this local folder. Use Copy to Local Folders on a downloaded server message.",
        })
    }).collect();
    Ok(json!({
        "id": ACCOUNT_ID, "platform": "local", "mailTransport": "local", "isLocal": true,
        "name": "Local Folders", "label": "Local Folders", "email": "", "displayEmail": "On this computer",
        "isConnected": false, "delimiter": "/", "folders": { "primary": folders, "more": [] },
    }))
}
