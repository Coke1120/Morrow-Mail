//! JSON adapter for the Node differential check only.
use morrow_mailbox_transfer::{self as core, recovery::*, Backend, Folder, Item, Transfer, Uid};
use serde_json::{json, Value};
use std::io;

const COPY: &[(&str, CopyPhase)] = &[
    ("prepared", CopyPhase::Prepared),
    ("unknown", CopyPhase::Unknown),
    ("unverified", CopyPhase::Unverified),
    ("verified", CopyPhase::Verified),
    ("not_uploaded", CopyPhase::NotUploaded),
];
const MOVE: &[(&str, MovePhase)] = &[
    ("prepared", MovePhase::Prepared),
    ("source_unknown", MovePhase::SourceUnknown),
    ("source_trashed", MovePhase::SourceTrashed),
    ("not_trashed", MovePhase::NotTrashed),
];
const FOLDER: &[(&str, FolderPhase)] = &[
    ("pending", FolderPhase::Pending),
    ("paused", FolderPhase::Paused),
    ("running", FolderPhase::Running),
    ("recoverable", FolderPhase::Recoverable),
    ("uncertain", FolderPhase::Uncertain),
    ("cancelled", FolderPhase::Cancelled),
    ("deleted", FolderPhase::Deleted),
    ("restored", FolderPhase::Restored),
    ("created", FolderPhase::Created),
];

fn phase<T: Copy>(table: &[(&str, T)], name: &str) -> T {
    table.iter().find(|(key, _)| *key == name).unwrap().1
}

fn name<'a, T: PartialEq>(table: &'a [(&str, T)], phase: T) -> &'a str {
    table.iter().find(|(_, value)| *value == phase).unwrap().0
}

fn outcome<T: serde::Serialize>(result: Result<T, &'static str>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(code) => json!({ "code": code }),
    }
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn uid(value: &Value) -> Uid<'_> {
    if let Some(number) = value.as_f64() {
        Uid::Number(number)
    } else if let Some(text) = value.as_str() {
        Uid::Decimal(text)
    } else {
        Uid::Missing
    }
}

fn folder(value: &Value) -> Folder<'_> {
    Folder {
        id: string(&value["id"]),
        name: string(&value["name"]),
        kind: string(&value["type"]),
        well_known: string(&value["wellKnown"]),
        selectable: value["selectable"].as_bool(),
        read_only: value["readOnly"].as_bool().unwrap_or(false),
        editable: value["editable"].as_bool().unwrap_or(false),
    }
}

fn answer(row: &Value) -> Value {
    let is = |key: &str| row[key].as_bool().unwrap_or(false);
    let field = |key: &str| string(&row[key]);
    let backend = match field("backend") {
        "gmail" => Backend::Gmail,
        _ => Backend::Imap,
    };
    match field("op") {
        "review" => {
            let transfer = if field("transfer") == "move" {
                Transfer::Move
            } else {
                Transfer::Copy
            };
            let items: Vec<_> = row["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| Item {
                    email_id: string(&item["emailId"]),
                    account_id: string(&item["accountId"]),
                })
                .collect();
            outcome(core::validate_review(
                transfer,
                &items,
                row["mode"].as_str(),
            ))
        }
        "destination" => outcome(core::check_destination(is("local"), is("ownerMatches"))),
        "source" => outcome(core::check_source(
            field("account"),
            field("destination"),
            is("ownerMatches"),
            is("local"),
            is("draft"),
            uid(&row["uid"]).is_confirmed() && uid(&row["uidValidity"]).is_confirmed(),
            is("sameServerMailbox"),
        )),
        "move_source" => outcome(core::check_move_source(
            is("local"),
            field("profile"),
            field("auth"),
            field("transport"),
        )),
        "receipt_owner" => outcome(core::check_folder_receipt_owner(
            row["owner"].as_str(),
            field("account"),
        )),
        "permission" => json!(core::destination_permission(
            &folder(&row["folder"]),
            backend
        )),
        "protected" => json!(core::protected_folder(
            (!row["folder"].is_null())
                .then(|| folder(&row["folder"]))
                .as_ref()
        )),
        "folder_policy" => {
            let parent = folder(&row["folder"]);
            json!({
                "create": core::folder_creation_allowed(backend, field("delimiter"), Some(&parent), is("noInferiors")),
                "deleteBlock": core::folder_delete_block(&parent, backend, is("gmailImap"), is("active"), is("busy")),
            })
        }
        "folder" => {
            let parent = (!row["parent"].is_null()).then(|| folder(&row["parent"]));
            let existing: Vec<_> = row["existing"]
                .as_array()
                .unwrap()
                .iter()
                .map(folder)
                .collect();
            outcome(core::folder_target(
                field("input"),
                field("delimiter"),
                backend,
                parent.as_ref(),
                &existing,
            ))
        }
        "verified_copy" => outcome(require_verified_copy(
            row["phase"].as_str().map(|value| phase(COPY, value)),
            is("receiptMatches"),
        )),
        "copy_restart" => json!(name(COPY, phase(COPY, field("phase")).on_restart())),
        "move_restart" => json!(name(MOVE, phase(MOVE, field("phase")).on_restart())),
        "folder_restart" => json!(phase(FOLDER, field("phase"))
            .on_restart()
            .map(|(next, reason)| [name(FOLDER, next), reason])),
        "copy_failure" => json!(name(
            COPY,
            copy_failure(is("submitted"), row["issued"].as_bool(), is("rejected"))
        )),
        "move_failure" => {
            json!(
                move_failure(is("submitted"), is("acknowledged"), row["issued"].as_bool())
                    .map(|next| name(MOVE, next))
            )
        }
        "folder_failure" => json!(phase(FOLDER, field("phase"))
            .on_failure(is("rejected"))
            .map(|(next, reason)| [name(FOLDER, next), reason])),
        "attempt" => outcome(next_move_attempt(Some((
            phase(MOVE, field("phase")),
            row["attempt"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(0),
        )))),
        op => panic!("Unknown parity operation: {op}"),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let requests: Vec<Value> = serde_json::from_reader(io::stdin().lock())?;
    let results: Vec<_> = requests.iter().map(answer).collect();
    serde_json::to_writer(io::stdout().lock(), &results)?;
    Ok(())
}
