#![forbid(unsafe_code)]

use std::io;
use std::path::Path;

use morrow_attachment_store::{
    body_progress, cache, filename, preview, requests, save_list, saved_location, EntryIdentity,
    Error,
};
use serde_json::{json, Value};

#[derive(serde::Serialize)]
#[serde(untagged)]
enum Reply {
    Value(Value),
    // Keep preview cells out of Value, which cannot hold an unpaired surrogate.
    Preview(preview::Preview),
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cases: Vec<Value> = serde_json::from_reader(io::stdin().lock())?;
    let replies: Vec<_> = cases
        .iter()
        .map(|case| check(case).unwrap_or_else(|error| Reply::Value(json!({ "error": error }))))
        .collect();
    serde_json::to_writer(io::stdout().lock(), &replies)?;
    Ok(())
}

fn check(case: &Value) -> Result<Reply, Error> {
    let style = match case["style"].as_str() {
        Some("win32") => filename::PathStyle::Windows,
        Some("posix") => filename::PathStyle::Posix,
        _ => filename::PathStyle::native(),
    };
    Ok(Reply::Value(match case["op"].as_str().unwrap() {
        "keys" => {
            let account = &case["account"];
            let connection = cache::connection_key(account);
            let snapshot =
                cache::snapshot_key(&account["id"], &case["epoch"], &connection, &case["row"]);
            let part = cache::part_key(&snapshot, case.get("id"));
            let transfer =
                cache::transfer_key(part.clone(), case["limit"].as_u64().unwrap() as usize);
            json!({ "connection": connection, "snapshot": snapshot, "part": part, "transfer": transfer })
        }
        "cache" => cache_steps(case),
        "requestId" => json!(requests::request_id(&case["id"])?),
        "selection" => {
            let params = &case["params"];
            let message_id = requests::message_id(params);
            let picked = if message_id == &case["rowId"] {
                requests::select(
                    params,
                    &case["mailbox"],
                    case["files"].as_array().unwrap(),
                    case["all"] == true,
                )?
            } else {
                None
            };
            json!({ "messageId": message_id, "files": picked })
        }
        "kind" => {
            let kind = preview::kind(&case["file"]);
            json!({ "kind": kind.map(|k| json!(k)).unwrap_or(json!("")), "maxBytes": preview::max_bytes(kind) })
        }
        "preview" => {
            let kind = match case["kind"].as_str() {
                Some("csv") => preview::Kind::Csv,
                Some("tsv") => preview::Kind::Tsv,
                Some("zip") => preview::Kind::Zip,
                _ => unreachable!("preview kind"),
            };
            let bytes = if let Some(len) = case["length"].as_u64() {
                vec![b'x'; len as usize]
            } else if let Some(hex) = case["hex"].as_str() {
                (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                    .collect()
            } else {
                case["text"].as_str().unwrap().as_bytes().to_vec()
            };
            return preview::parse(&bytes, kind).map(Reply::Preview);
        }
        "filename" => {
            let original = case["original"].as_str().unwrap_or_default();
            let path = case["target"].as_str().unwrap();
            let (stem, suffix) = filename::parts(original);
            json!({ "parts": { "stem": stem, "suffix": suffix },
              "proposed": case["stem"].as_str().and_then(|stem| filename::proposed(stem, original)).unwrap_or_default(),
              "native": filename::native_target(path, original, style),
              "absolute": style.is_absolute(path), "basename": style.basename(path) })
        }
        "plan" => {
            let existing: Vec<String> = serde_json::from_value(case["existing"].clone()).unwrap();
            let files = save_list::plan(&case["directory"], &case["sources"], &existing, style)?;
            let directory = Path::new(case["real"].as_str().unwrap());
            let targets = files
                .iter()
                .map(|f| save_list::reviewed_target(directory, &f.filename))
                .collect::<Result<Vec<_>, _>>()?;
            json!({ "files": files, "targets": targets })
        }
        "reviewedTarget" => json!(save_list::reviewed_target(
            Path::new(case["directory"].as_str().unwrap()),
            case["filename"].as_str().unwrap()
        )
        .ok()),
        "directory" => {
            let directory = |value: &Value| save_list::DirectoryIdentity {
                real: value["real"].as_str().unwrap().into(),
                entry: entry_identity(value),
            };
            let current = case.get("current").map(directory);
            json!(
                save_list::check_directory(&directory(&case["reviewed"]), current.as_ref()).is_ok()
            )
        }
        "budget" => {
            let mut budget = save_list::TransferBudget::default();
            Value::Array(
                case["sources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|source| {
                        let limit = budget.read_limit(&source["size"]).ok();
                        let accepted = limit.is_some()
                            && budget
                                .charge(source["actual"].as_u64().unwrap() as usize)
                                .is_ok();
                        json!({ "limit": limit, "accepted": accepted })
                    })
                    .collect(),
            )
        }
        "location" => location(case, style),
        "body" => body_steps(case),
        _ => unreachable!("unknown parity case"),
    }))
}

fn cache_steps(case: &Value) -> Value {
    let mut cache =
        cache::CompletedCache::new(serde_json::from_value(case["limits"].clone()).unwrap());
    Value::Array(
        case["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| {
                let at = step["at"].as_i64().unwrap();
                let key = step["key"].as_str().unwrap_or_default();
                let account = step["account"].as_str().unwrap_or("mailbox");
                let generation = step["generation"].as_str().unwrap_or_default();
                let result = match step["action"].as_str().unwrap() {
                    "get" => {
                        if let Some(data) = cache.hit(key, at) {
                            json!({ "size": data.len(), "first": data.first(), "cached": true })
                        } else {
                            let size = step["size"].as_u64().unwrap() as usize;
                            let fill = step["fill"].as_u64().unwrap_or_default() as u8;
                            let data = vec![fill; size];
                            let result =
                                json!({ "size": size, "first": data.first(), "cached": false });
                            cache.store(key.into(), account.into(), generation.into(), data, at);
                            result
                        }
                    }
                    "describe" => json!(cache.describe(account, key, at).map(|e| e.size)),
                    "read" => json!(cache
                        .read_completed(
                            account,
                            key,
                            generation,
                            step["maxBytes"].as_i64().unwrap_or_default(),
                            at
                        )
                        .map(<[u8]>::len)),
                    "invalidate" => {
                        cache.invalidate_account(account);
                        Value::Null
                    }
                    _ => unreachable!("unknown cache step"),
                };
                let (bytes, entries) = cache.stats();
                json!({ "result": result, "bytes": bytes, "entries": entries })
            })
            .collect(),
    )
}

fn entry_identity(stat: &Value) -> EntryIdentity {
    EntryIdentity {
        dev: stat["dev"].as_str().unwrap().parse().unwrap(),
        ino: stat["ino"].as_str().unwrap().parse().unwrap(),
        birthtime_ns: stat["birthtimeNs"].as_str().unwrap().parse().unwrap(),
    }
}

fn file_identity(stat: &Value) -> Option<saved_location::FileIdentity> {
    stat.is_object().then(|| saved_location::FileIdentity {
        entry: entry_identity(stat),
        mtime_ns: stat["mtimeNs"].as_str().unwrap().parse().unwrap(),
        ctime_ns: stat["ctimeNs"].as_str().unwrap().parse().unwrap(),
        size: stat["size"].as_str().unwrap().parse().unwrap(),
    })
}

fn location(case: &Value, style: filename::PathStyle) -> Value {
    let mut store =
        saved_location::SavedLocations::new(case["readerUrl"].as_str().unwrap().into(), style);
    let frame: saved_location::ReaderFrame = serde_json::from_value(case["frame"].clone()).unwrap();
    let capture = store.capture(&frame);
    if case["navigateBeforeFinish"] == true {
        store.navigated();
    }
    let receipt = capture.and_then(|generation| {
        let identity = file_identity(&case["written"])?;
        let file = saved_location::SavedFile {
            target: case["target"].as_str().unwrap().into(),
            identity,
        };
        store.finish(
            generation,
            &frame,
            file,
            case["token"].as_str().unwrap().into(),
            case["at"].as_f64().unwrap(),
        )
    });
    let attempts: Vec<_> = case["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| {
            let frame = serde_json::from_value(step["frame"].clone()).unwrap();
            let at = step["at"].as_f64().unwrap();
            let check = store.begin_reveal(&frame, &step["params"], at);
            if step["navigateAfter"] == true {
                store.navigated();
            }
            if let Ok(check) = check {
                assert_eq!(Some(check.target()), case["target"].as_str());
                let after = step["after"].as_f64().unwrap_or(at);
                store
                    .confirm_reveal(
                        check,
                        &frame,
                        file_identity(&case["current"]).as_ref(),
                        after,
                    )
                    .is_ok()
            } else {
                false
            }
        })
        .collect();
    json!({ "captured": capture.is_some(), "receipt": receipt, "attempts": attempts })
}

fn body_steps(case: &Value) -> Value {
    let mut body = body_progress::BodyProgress::new(
        case["session"].as_str().unwrap().into(),
        case["startedAt"].as_i64().unwrap(),
    );
    Value::Array(
        case["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| {
                let at = step["at"].as_i64().unwrap();
                let token = step["token"].as_u64().unwrap_or_default();
                let generation = step["generation"].as_u64().unwrap_or_default();
                let account = step["accountId"].as_str().unwrap_or_default();
                let validate =
                    |_: &str, _: u64, _: &body_progress::Identity| step["valid"] != false;
                match step["action"].as_str().unwrap() {
                    "queue" => json!(body.queue(
                        account.into(),
                        step["source"].as_str().unwrap_or_default(),
                        generation
                    )),
                    "start" => {
                        body.start(token);
                        Value::Null
                    }
                    "finish" => {
                        let identity = serde_json::from_value(step["identity"].clone()).unwrap();
                        body.finish(
                            token,
                            step["result"].as_str().unwrap_or_default(),
                            identity,
                            at,
                            validate,
                        );
                        Value::Null
                    }
                    "target" => json!(body.incomplete_target(account, generation, validate)),
                    "changed" => {
                        body.changed();
                        Value::Null
                    }
                    "snapshot" => json!(body.snapshot(
                        &serde_json::from_value(step["input"].clone()).unwrap(),
                        || at,
                        validate
                    )),
                    _ => unreachable!("unknown body progress step"),
                }
            })
            .collect(),
    )
}
