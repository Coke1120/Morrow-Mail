#![forbid(unsafe_code)]

//! Batched JSON adapter for the production Node differential check.
use morrow_compose_reply::{self as core, forward, headers, identity, ipc, list, reply};
use morrow_ipc_dispatcher::{spoke::SpokeHost, Window};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io,
    path::{Path, PathBuf},
};

fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or("")
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn outcome<T: serde::Serialize, E: AsRef<str>>(result: Result<T, E>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error.as_ref() }),
    }
}

fn answer(row: &Value) -> Value {
    let text = |key| field(row, key);
    let input = &row["input"];
    let kind = text("kind");
    let settings = &row["settings"];
    let account = &row["account"];
    let parsed = rows(&row["parsed"]);
    let parse = |header: &str| rows(&row["parserRows"][header]).to_vec();
    let metadata = |id: &str| row["metadata"].get(id);
    let limit = row["limit"].as_f64().unwrap_or(f64::NAN);
    match text("op") {
        "address" => json!(core::address(text("input"))),
        "addresses" => json!(core::addresses(input)),
        "settings" => outcome(identity::normalize_settings(input)),
        "resolve" => identity::resolve(account, &row["message"], settings, kind, text("explicit")),
        "account" => identity::account_identity(account, settings),
        "outgoing" => outcome(identity::outgoing_identity(account, settings, text("explicit"), row.get("name"))
            .map(|value| json!({ "identity": value, "mime": identity::mime_from(&value) }))),
        "defaults" => identity::defaults(text("from"), account, settings, kind),
        "open_seeds" => identity::open_seeds(row["locked"] == true, text("cc"), text("bcc")),
        "seeds" => identity::apply_seeds(&row["seeds"], &row["defaults"], &row["fields"], &row["own"]),
        "seed" => reply::seed(&row["message"], kind, &row["own"]),
        "context" => {
            let (to, cc) = reply::contextual_parties(&row["message"], &row["context"], kind == "all");
            json!({ "to": to, "cc": cc })
        },
        "mime" => reply::mime_fields(input),
        "flags" => reply::from_flags(input.as_array().map(Vec::as_slice)),
        "patch" => reply::disposition_patch(input),
        "reply_to" => json!(headers::reply_to(input)),
        "headers" => headers::recipient_headers(text("raw"), &row["replyTo"], &row["received"], parse),
        "sender" => {
            let (address, name) = headers::header_parts(field(input, "from_addr"), parsed);
            json!({ "parts": { "address": address, "name": name },
                "bare": headers::bare_address(field(input, "from_addr")),
                "address": headers::saved_address(input, parsed),
                "name": identity::saved_name(input, parsed),
                "matches": headers::cached_name_matches(input, parsed) })
        },
        "to_me" => json!(u8::from(headers::to_me(text("input"), text("owner"), parse))),
        "list" => json!({
            "normalize": list::normalize(text("needle")),
            "text": list::text(text("subject"), text("from"), text("snippet")),
            "connected": list::connected_text(text("displaySubject"), text("from"), text("displaySnippet"), text("name"), text("address")),
            "savedTo": list::saved_to(text("input")),
            "first": list::first_draft_to(text("input")),
            "matches": u8::from(list::matches_draft_to(text("input"), &list::normalize(text("needle")))),
        }),
        "review" => outcome(forward::review(&row["sources"], metadata, limit)),
        "read" => outcome(forward::verify_selection(&row["sources"], metadata, text("proof"), limit).and_then(|selected| {
            selected.iter().map(|item| {
                let bytes = row["rawBytes"][item.id].as_array().map(|data|
                    data.iter().map(|b| u8::try_from(b.as_u64().unwrap()).unwrap()).collect::<Vec<_>>());
                item.verify_bytes(bytes.as_deref())?;
                Ok(json!({ "filename": item.filename, "mimeType": forward::MIME_TYPE, "fileBytes": bytes }))
            }).collect::<Result<Vec<_>, &'static str>>()
        })),
        op => panic!("unknown parity operation {op}"),
    }
}

struct ParityHost {
    profile: PathBuf,
    events: Vec<(String, Value)>,
}

impl SpokeHost for ParityHost {
    fn profile_dir(&self) -> Option<&Path> {
        Some(&self.profile)
    }
    fn window(&self) -> Window {
        Window::Main
    }
    fn reader_seed(&self) -> Option<&Value> {
        None
    }
    fn emit_event(&mut self, channel: &str, payload: Value) {
        self.events.push((channel.to_owned(), payload));
    }
    fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
        Ok(())
    }
    fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn diagnostics_note(&mut self, _stage: &str, _message: &str) {}
}

fn run_b23_ipc() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Call {
        channel: String,
        payload: Value,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RequestBatch {
        profile_dir: PathBuf,
        calls: Vec<Call>,
    }
    let batch: RequestBatch = serde_json::from_reader(io::stdin().lock())?;
    let mut host = ParityHost {
        profile: batch.profile_dir,
        events: Vec::new(),
    };
    let results: Vec<Value> = batch
        .calls
        .iter()
        .map(|call| {
            host.events.clear();
            let reply = ipc::dispatch(&mut host, &call.channel, &call.payload);
            json!({
                "reply": reply,
                "events": host.events.clone(),
            })
        })
        .collect();
    serde_json::to_writer(io::stdout().lock(), &results)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--b2-3-ipc") {
        return run_b23_ipc();
    }
    let input: Vec<Value> = serde_json::from_reader(io::stdin().lock())?;
    let output: Vec<_> = input.iter().map(answer).collect();
    serde_json::to_writer(io::stdout().lock(), &output)?;
    Ok(())
}
