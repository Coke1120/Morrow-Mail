#![forbid(unsafe_code)]

use morrow_ipc_bridge::InvokeChannel;
use morrow_ipc_dispatcher::{
    dedicated::{
        dispatch_with_arg, method_summary, open_email_for_reader_payload,
        parse_quit_scheduled_choice, parse_quit_scheduled_shown, parse_update_prepared,
    },
    domain::{
        bot_get_access_snapshot, classify_invoke, envelope_result, is_credential_free_channel,
        parse_list_templates_request, parse_preview_attachment_request, BotAccountEntry,
    },
    event_bus::{DocumentId, EventBus, SubscriptionId},
    max_payload_bytes, normalize_error, route, Operation, Payload, Window,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

#[derive(Deserialize)]
#[serde(tag = "request", rename_all = "camelCase", deny_unknown_fields)]
enum Command {
    Route {
        window: Window,
        operation: Operation,
        channel: String,
        payload: Payload,
    },
    NormalizeError {
        error: Value,
    },
    BindDocument {
        window: Window,
    },
    NavigateDocument {
        #[serde(rename = "documentId")]
        document_id: u64,
    },
    DisposeDocument {
        #[serde(rename = "documentId")]
        document_id: u64,
    },
    Subscribe {
        #[serde(rename = "documentId")]
        document_id: u64,
        channel: String,
    },
    Unsubscribe {
        #[serde(rename = "documentId")]
        document_id: u64,
        #[serde(rename = "subscriptionId")]
        subscription_id: u64,
    },
    Publish {
        #[serde(rename = "documentId")]
        document_id: Option<u64>,
        channel: String,
        #[serde(default)]
        data: Value,
    },
    Drain {
        #[serde(rename = "documentId")]
        document_id: u64,
    },
    InspectDedicated {
        window: Option<Window>,
        operation: Option<Operation>,
        channel: Option<String>,
        arg: Option<Value>,
        argc: Option<usize>,
    },
    InspectDomain {
        channel: String,
        #[serde(default)]
        payload: Value,
        seed: Option<Value>,
    },
    InspectMaxPayload {
        channel: String,
    },
}

fn handle_inspect_domain(channel: &str, payload: &Value, seed: Option<&Value>) -> Value {
    let policy = InvokeChannel::try_from(channel).ok().map(classify_invoke);
    let admitted = is_credential_free_channel(channel);
    let contract = match channel {
        "mail:listTemplates" => match parse_list_templates_request(payload) {
            Ok(req) => json!({ "ok": true, "accountId": req.account_id }),
            Err(err) => json!(err),
        },
        "mail:previewAttachmentData" => match parse_preview_attachment_request(seed, payload) {
            Ok(req) => json!({
                "ok": true,
                "accountId": req.account_id,
                "emailId": req.email_id,
                "attachmentId": req.attachment_id,
            }),
            Err(err) => json!(err),
        },
        "bot:getAccess" => {
            let accounts: Vec<BotAccountEntry> = payload
                .get("accounts")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!({ "ok": true, "snapshot": bot_get_access_snapshot(accounts) })
        }
        _ => Value::Null,
    };
    json!({
        "admitted": admitted,
        "policy": policy,
        "contract": contract,
        "sampleOk": envelope_result(Ok(json!({ "channel": channel }))),
    })
}

fn main() -> io::Result<()> {
    let mut output = io::stdout().lock();
    let mut bus = EventBus::default();
    for line in io::stdin().lock().lines() {
        let reply = match serde_json::from_str(&line?) {
            Ok(Command::Route {
                window,
                operation,
                channel,
                payload,
            }) => match route(window, operation, &channel, payload) {
                Ok(owner) => json!({ "owner": owner }),
                Err(error) => json!({ "rejection": error }),
            },
            Ok(Command::NormalizeError { error }) => json!(normalize_error(&error)),
            Ok(Command::BindDocument { window }) => {
                json!({ "documentId": bus.bind_document(window) })
            }
            Ok(Command::NavigateDocument { document_id }) => {
                let doc = DocumentId(document_id);
                json!({
                    "navigated": bus.navigate_document(doc),
                    "generation": bus.navigation_generation(doc),
                })
            }
            Ok(Command::DisposeDocument { document_id }) => {
                json!({ "disposed": bus.dispose_document(DocumentId(document_id)) })
            }
            Ok(Command::Subscribe {
                document_id,
                channel,
            }) => match bus.subscribe(DocumentId(document_id), &channel) {
                Ok(sub) => json!({ "subscriptionId": sub }),
                Err(error) => json!({ "rejection": error }),
            },
            Ok(Command::Unsubscribe {
                document_id,
                subscription_id,
            }) => json!({
                "unsubscribed": bus.unsubscribe(DocumentId(document_id), SubscriptionId(subscription_id)),
            }),
            Ok(Command::Publish {
                document_id,
                channel,
                data,
            }) => {
                let res = match document_id {
                    Some(id) => bus.publish_to_document(DocumentId(id), &channel, data),
                    None => bus.broadcast(&channel, data),
                };
                match res {
                    Ok(outcome) => json!(outcome),
                    Err(error) => json!({ "rejection": error }),
                }
            }
            Ok(Command::Drain { document_id }) => {
                json!({ "events": bus.drain(DocumentId(document_id)) })
            }
            Ok(Command::InspectDedicated {
                window,
                operation,
                channel,
                arg,
                argc,
            }) => match (window, operation, channel) {
                (Some(window), Some(operation), Some(channel)) => {
                    let count = argc.unwrap_or_else(|| usize::from(arg.is_some()));
                    match dispatch_with_arg(window, operation, &channel, arg.as_ref(), count) {
                        Ok(owner) => {
                            let value = arg.as_ref().unwrap_or(&Value::Null);
                            let parsed = match channel.as_str() {
                                "app:quitScheduledShown" => parse_quit_scheduled_shown(value)
                                    .map(|nonce| json!({ "nonce": nonce })),
                                "app:quitScheduledChoice" => parse_quit_scheduled_choice(value)
                                    .map(|(nonce, choice)| json!({ "nonce": nonce, "choice": choice })),
                                "host:updatePrepared" => parse_update_prepared(value)
                                    .map(|(nonce, ok)| json!({ "nonce": nonce, "ok": ok })),
                                "mail:openEmail" => Ok(open_email_for_reader_payload(value)),
                                _ => Ok(Value::Null),
                            };
                            match parsed {
                                Ok(detail) => json!({ "owner": owner, "detail": detail }),
                                Err(error) => json!({ "rejection": error }),
                            }
                        }
                        Err(error) => json!({ "rejection": error }),
                    }
                }
                _ => method_summary(),
            },
            Ok(Command::InspectDomain {
                channel,
                payload,
                seed,
            }) => handle_inspect_domain(&channel, &payload, seed.as_ref()),
            Ok(Command::InspectMaxPayload { channel }) => {
                json!({ "channel": channel, "maxBytes": max_payload_bytes(&channel) })
            }
            Err(_) => json!({ "rejection": "invalidPayload" }),
        };
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}
