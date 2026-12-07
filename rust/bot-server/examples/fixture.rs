#![forbid(unsafe_code)]

// Synthetic transport probe, with no provider or production profile integration.
use morrow_bot_server::{bind, serve, Backend, Call, Failure, Grant, Reply};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

struct Fixture {
    path: PathBuf,
    proposals: Mutex<BTreeMap<(String, String), Value>>,
}

fn verifier(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut result = [0u8; 32];
    for (i, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(result)
}

fn strings(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

impl Backend for Fixture {
    fn grant(&self, key_id: &str) -> Option<Grant> {
        let store: Value = serde_json::from_slice(&std::fs::read(&self.path).ok()?).ok()?;
        if store["enabled"] != true {
            return None;
        }
        let row = store["grants"]
            .as_array()?
            .iter()
            .find(|row| row["keyId"] == key_id)?;
        if !row["revokedAt"].is_null() || row["installationId"] != store["installationId"] {
            return None;
        }
        let expires_at = match row["expiry"]["kind"].as_str()? {
            "never" => None,
            "finite" => Some(SystemTime::from(
                time::OffsetDateTime::parse(
                    row["expiry"]["expiresAt"].as_str()?,
                    &time::format_description::well_known::Rfc3339,
                )
                .ok()?,
            )),
            _ => return None,
        };
        Some(Grant {
            client_id: row["clientId"].as_str()?.to_owned(),
            installation_id: row["installationId"].as_str()?.to_owned(),
            verifier: verifier(row["verifier"].as_str()?)?,
            revision: row["revision"].as_u64()?,
            expires_at,
            account_ids: strings(&row["accountIds"])?,
            capabilities: strings(&row["capabilities"])?,
        })
    }

    async fn execute(&self, grant: Grant, call: Call) -> Result<Reply, Failure> {
        let mut meta = json!({
            "observedAt": "2026-01-01T00:00:00.000Z", "source": "host", "stale": null,
            "offline": null, "warnings": [], "contentTrust": "untrusted_mail_data",
        });
        let params = call.params;
        match call.operation.as_str() {
            "draft.proposals.submit" => {
                let key = params["idempotencyKey"].as_str().ok_or("INVALID_REQUEST")?;
                let body = params["bodyText"].as_str().ok_or("INVALID_REQUEST")?;
                let mut proposals = self.proposals.lock().map_err(|_| "INTERNAL")?;
                let scope = (grant.client_id, key.to_owned());
                let replay = proposals.contains_key(&scope);
                if replay && proposals.get(&scope) != Some(&params) {
                    return Err("INVALID_REQUEST".into());
                }
                let data = json!({
                    "proposalId": "dprop-1234567890abcdef00", "accountId": params["accountId"],
                    "status": "pending", "subject": params["subject"], "to": params["to"], "cc": [],
                    "bcc": [], "createdAt": "2026-01-01T00:00:00.000Z", "expiresAt": "2026-01-02T00:00:00.000Z",
                    "revision": 1, "reviewInMorrow": true, "sends": false, "providerDraft": false,
                    "bodyStored": true, "bodyBytes": body.len(), "idempotentReplay": replay,
                });
                proposals.insert(scope, params);
                Ok(Reply { data, meta })
            }
            "draft.proposals.list" if params["limit"] == 99 => Ok(Reply {
                data: json!("x".repeat(129 * 1024)),
                meta,
            }),
            "draft.proposals.list" if params["limit"] == 98 => {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                Err("INTERNAL".into())
            }
            "draft.proposals.list" => {
                meta["warnings"] = json!([]);
                Ok(Reply {
                    data: json!([]),
                    meta,
                })
            }
            "mail.send" => {
                // Compare with the receipt produced by the Node fixture, without sending mail.
                let path = self.path.with_file_name("bot-send-receipts.json");
                let data = std::fs::read(path).map_err(|_| "INTERNAL")?;
                let store: Value = serde_json::from_slice(&data).map_err(|_| "INTERNAL")?;
                let receipt = store["receipts"]
                    .as_array()
                    .ok_or("INTERNAL")?
                    .iter()
                    .find(|row| row["requestId"].as_str() == call.request_id.as_deref())
                    .ok_or("UNAUTHENTICATED")?;
                Err(Failure {
                    audit_id: receipt["auditId"].as_str().map(str::to_owned),
                    state: receipt["state"].as_str().map(str::to_owned),
                    message_id: receipt["messageId"].as_str().map(str::to_owned),
                    ..Failure::from("SEND_REJECTED")
                })
            }
            _ => Err("UNKNOWN_OPERATION".into()),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or_else(|| io::Error::other("fixture store required"))?;
    let listener = bind(0).await?;
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = io::stdin().read_line(&mut String::new());
        let _ = stop.send(());
    });
    println!("{}", listener.local_addr()?.port());
    serve(
        listener,
        Fixture {
            path: path.into(),
            proposals: Mutex::default(),
        },
        async {
            let _ = shutdown.await;
        },
    )
    .await
}
