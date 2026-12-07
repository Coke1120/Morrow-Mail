#![forbid(unsafe_code)]

use morrow_bot_server::{bind, serve, Backend, Call, Failure, Grant, Reply, PORT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReceiptRecord {
    request_id: String,
    operation: String,
    client_id: String,
    params: Value,
    execution_count: u64,
    state: String,
    receipt_id: String,
    audit_id: String,
    message_id: String,
}

struct BridgeState {
    store_path: PathBuf,
    receipts_path: PathBuf,
    receipts: Mutex<BTreeMap<String, ReceiptRecord>>,
}

fn hex_verifier(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (idx, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[idx * 2..idx * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

impl BridgeState {
    fn read_store(&self) -> Option<Value> {
        let bytes = std::fs::read(&self.store_path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn max_writes_for(&self, client_id: &str) -> u64 {
        let Some(store) = self.read_store() else {
            return 0;
        };
        let Some(grants) = store["grants"].as_array() else {
            return 0;
        };
        grants
            .iter()
            .find(|row| row["clientId"].as_str() == Some(client_id) && row["revokedAt"].is_null())
            .and_then(|row| row["maxWrites"].as_u64())
            .unwrap_or(1)
    }

    fn persist_receipts(&self, map: &BTreeMap<String, ReceiptRecord>) -> Result<(), Failure> {
        let bytes = serde_json::to_vec_pretty(map).map_err(|_| Failure::from("INTERNAL"))?;
        let tmp = self.receipts_path.with_extension("json.tmp");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|_| Failure::from("INTERNAL"))?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| Failure::from("INTERNAL"))?;
        drop(file);
        std::fs::rename(&tmp, &self.receipts_path).map_err(|_| Failure::from("INTERNAL"))
    }
}

impl Backend for BridgeState {
    fn grant(&self, key_id: &str) -> Option<Grant> {
        let store = self.read_store()?;
        if store["enabled"] != true {
            return None;
        }
        let row = store["grants"]
            .as_array()?
            .iter()
            .find(|row| row["keyId"].as_str() == Some(key_id))?;
        if !row["revokedAt"].is_null() || row["installationId"] != store["installationId"] {
            return None;
        }
        Some(Grant {
            client_id: row["clientId"].as_str()?.to_owned(),
            installation_id: row["installationId"].as_str()?.to_owned(),
            verifier: hex_verifier(row["verifier"].as_str()?)?,
            revision: row["revision"].as_u64()?,
            expires_at: None,
            account_ids: string_list(&row["accountIds"])?,
            capabilities: string_list(&row["capabilities"])?,
        })
    }

    async fn execute(&self, grant: Grant, call: Call) -> Result<Reply, Failure> {
        let meta = json!({
            "observedAt": "2026-12-05T19:00:00.000Z",
            "source": "host",
            "stale": null,
            "offline": null,
            "warnings": [],
            "contentTrust": "untrusted_mail_data",
        });
        match call.operation.as_str() {
            "bridge.describe" => Ok(Reply {
                data: json!({
                    "operations": [
                        "bridge.describe",
                        "accounts.list",
                        "mail.list_cached",
                        "mail.archive",
                        "mail.send"
                    ]
                }),
                meta,
            }),
            "accounts.list" => Ok(Reply {
                data: json!({
                    "accounts": [{
                        "accountId": "synthetic-alpha",
                        "email": "alpha@example.invalid",
                    }]
                }),
                meta,
            }),
            "mail.list_cached" => Ok(Reply {
                data: json!({
                    "accountId": call.params["accountId"],
                    "folder": call.params["folder"],
                    "messages": [],
                }),
                meta,
            }),
            "mail.send" | "mail.archive" => {
                let req_id = call
                    .request_id
                    .as_deref()
                    .ok_or_else(|| Failure::from("INVALID_REQUEST"))?
                    .to_ascii_lowercase();
                let mut receipts = self
                    .receipts
                    .lock()
                    .map_err(|_| Failure::from("INTERNAL"))?;
                if let Some(existing) = receipts.get(&req_id) {
                    if existing.operation != call.operation || existing.params != call.params {
                        return Err(Failure::from("INVALID_REQUEST"));
                    }
                    if call.operation == "mail.send" {
                        return Err(Failure {
                            code: "SEND_OUTCOME_UNKNOWN",
                            retry_after_ms: None,
                            audit_id: Some(existing.audit_id.clone()),
                            state: Some(existing.state.clone()),
                            message_id: Some(existing.message_id.clone()),
                        });
                    }
                    return Ok(Reply {
                        data: json!({
                            "accountId": call.params["accountId"],
                            "messageId": call.params["messageId"],
                            "requestId": req_id,
                            "operation": call.operation,
                            "receiptId": existing.receipt_id,
                            "state": existing.state,
                            "providerConfirmed": false,
                            "idempotentReplay": true,
                        }),
                        meta,
                    });
                }

                let used = receipts
                    .values()
                    .filter(|r| r.client_id == grant.client_id)
                    .count() as u64;
                if used >= self.max_writes_for(&grant.client_id) {
                    return Err(Failure::from("RATE_LIMITED"));
                }

                let seq = receipts.len() + 1;
                let rec = ReceiptRecord {
                    request_id: req_id.clone(),
                    operation: call.operation.clone(),
                    client_id: grant.client_id,
                    params: call.params.clone(),
                    execution_count: 1,
                    state: "unknown".to_owned(),
                    receipt_id: format!("aaaaaaaa-bbbb-4ccc-8ddd-{seq:012}"),
                    audit_id: format!("audit-{seq}"),
                    message_id: format!("<synthetic-{seq}@example.invalid>"),
                };
                receipts.insert(req_id.clone(), rec.clone());
                self.persist_receipts(&receipts)?;

                if call.operation == "mail.send" {
                    return Err(Failure {
                        code: "SEND_OUTCOME_UNKNOWN",
                        retry_after_ms: None,
                        audit_id: Some(rec.audit_id),
                        state: Some(rec.state),
                        message_id: Some(rec.message_id),
                    });
                }
                Ok(Reply {
                    data: json!({
                        "accountId": call.params["accountId"],
                        "messageId": call.params["messageId"],
                        "requestId": req_id,
                        "operation": call.operation,
                        "receiptId": rec.receipt_id,
                        "state": rec.state,
                        "providerConfirmed": false,
                        "idempotentReplay": false,
                    }),
                    meta,
                })
            }
            _ => Err(Failure::from("UNKNOWN_OPERATION")),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let store_path = PathBuf::from(
        args.next()
            .ok_or_else(|| io::Error::other("state file path required"))?,
    );
    let mut port = PORT;
    if let Some(flag) = args.next() {
        if flag == "--port" {
            let val = args
                .next()
                .ok_or_else(|| io::Error::other("missing port number"))?;
            port = val
                .parse()
                .map_err(|_| io::Error::other("invalid port number"))?;
        } else {
            return Err(io::Error::other("unexpected CLI argument"));
        }
    }

    let receipts_path = store_path.with_extension("receipts.json");
    let listener = bind(port).await?;
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = io::stdin().read_line(&mut String::new());
        let _ = stop.send(());
    });
    println!("{}", listener.local_addr()?.port());
    io::stdout().flush()?;

    serve(
        listener,
        BridgeState {
            store_path,
            receipts_path,
            receipts: Mutex::default(),
        },
        async {
            let _ = shutdown.await;
        },
    )
    .await
}
