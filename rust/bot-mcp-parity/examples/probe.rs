use morrow_bot_mcp_parity::{parse_request, prepare_call, tool_reply, verify_reply, Batch};
use serde_json::{json, Value};
use std::io;

const TYPE: &str = "application/json";

fn text(value: &Value) -> &str {
    value.as_str().expect("test string")
}

fn probe(row: Value) -> Value {
    let operation = row["operation"].as_str().unwrap_or_default();
    match text(&row["kind"]) {
        "request" => match prepare_call(
            text(&row["token"]),
            text(&row["installation"]),
            operation,
            text(&row["id"]),
            &row["params"],
        ) {
            Ok(call) => {
                let body: Value = serde_json::from_str(&call.body).unwrap();
                json!({"body":body,"bytes":call.body.len(),"timeout":call.timeout.as_millis(),
                    "headers":{"authorization":call.authorization,"tailscale-app-capabilities":call.capability_marker,
                    "content-type":call.content_type,"accept":call.accept,"content-length":call.body.len().to_string()}})
            }
            Err(code) => json!({"error":code}),
        },
        "response" => match verify_reply(
            operation,
            text(&row["installation"]),
            text(&row["id"]),
            row["status"].as_u64().unwrap() as u16,
            text(&row["type"]),
            text(&row["body"]).as_bytes(),
        ) {
            Ok(reply) => json!({"value":reply.value()}),
            Err(code) => json!({"error":code}),
        },
        "rpc" => {
            let bytes: Vec<u8> = serde_json::from_value(row["bytes"].clone()).unwrap();
            parse_request(&bytes).map_or_else(
                |error| error.reply(),
                |request| json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
            )
        }
        "batch" => {
            let mut calls = Vec::new();
            let value = match Batch::new(operation, &row["args"]) {
                Err(value) => value,
                Ok(mut batch) => {
                    for response in row["responses"].as_array().unwrap() {
                        let Some(call) = batch.next_call() else { break };
                        calls.push(json!({"params":call.params,"id":call.request_id}));
                        let operation = call.operation.to_owned();
                        let id = call.request_id.to_owned();
                        let token = response["token"].as_str().unwrap_or(text(&row["token"]));
                        let prepared = batch.prepare_next(token, text(&row["installation"]));
                        let reply = if let Err(code) = prepared {
                            Err(code)
                        } else if let Some(error) = response["transport"].as_str() {
                            Err(error)
                        } else {
                            verify_reply(
                                &operation,
                                text(&row["installation"]),
                                &id,
                                response["status"].as_u64().unwrap() as u16,
                                TYPE,
                                response["body"].to_string().as_bytes(),
                            )
                        };
                        assert!(batch.record(reply));
                    }
                    batch.finish().expect("complete batch fixture")
                }
            };
            let line = tool_reply(text(&row["protocol"]), &row["id"], &value, 0).unwrap();
            json!({"calls":calls,"reply":serde_json::from_str::<Value>(&line).unwrap()})
        }
        kind => panic!("unknown fixture: {kind}"),
    }
}

fn main() {
    let rows: Vec<Value> = serde_json::from_reader(io::stdin().lock()).unwrap();
    serde_json::to_writer(
        io::stdout().lock(),
        &rows.into_iter().map(probe).collect::<Vec<_>>(),
    )
    .unwrap();
}
