use crate::{http::validate_token, prepare_call, uuid, BridgeCall, BridgeReply};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const INVALID_ARGS: &str = "Use the tool's declared arguments. Endpoint, credential, installation and operation overrides are unavailable. Writes require the original UUID requestId.";
const DUPLICATE: &str = "Each batch needs unique message IDs and unique per-message UUIDs.";
const UNCONFIRMED: &str = "WRITE_OUTCOME_UNCONFIRMED";
const CANCELLED: &str = "MCP_CANCELLED";

pub struct Batch {
    operation: String,
    account: String,
    is_read: Option<bool>,
    items: Vec<(String, String)>,
    results: Vec<Value>,
    stopped: Option<String>,
    credential_digest: Option<[u8; 32]>,
}

pub struct BatchCall<'a> {
    pub operation: &'a str,
    pub request_id: &'a str,
    pub params: Value,
}

fn identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        (1..=120).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    })
}

fn invalid(message: &str) -> Value {
    json!({"ok":false,"error":{"code":"INVALID_REQUEST","message":message}})
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(value) => !value.is_empty(),
        Value::Number(value) => value.as_f64() != Some(0.0),
        _ => true,
    }
}

impl Batch {
    /// Validate every explicit item before exposing the first bridge call.
    pub fn new(operation: &str, args: &Value) -> Result<Self, Value> {
        let invalid_args = || invalid(INVALID_ARGS);
        let is_read = match operation {
            "mail.archive" => None,
            "mail.mark_read" => Some(args["isRead"].as_bool().ok_or_else(invalid_args)?),
            _ => return Err(invalid_args()),
        };
        if args.as_object().map(|o| o.len()) != Some(2 + usize::from(is_read.is_some())) {
            return Err(invalid_args());
        }
        let account = identifier(&args["accountId"]).ok_or_else(invalid_args)?;
        let rows = args["items"]
            .as_array()
            .filter(|a| (1..=10).contains(&a.len()))
            .ok_or_else(invalid_args)?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            if row.as_object().map(|o| o.len()) != Some(2) {
                return Err(invalid_args());
            }
            let message = identifier(&row["messageId"]).ok_or_else(invalid_args)?;
            let id = row["requestId"]
                .as_str()
                .filter(|s| uuid(s))
                .ok_or_else(invalid_args)?;
            items.push((message.to_owned(), id.to_ascii_lowercase()));
        }
        let messages: HashSet<_> = items.iter().map(|(message, _)| message).collect();
        let ids: HashSet<_> = items.iter().map(|(_, id)| id).collect();
        if messages.len() != items.len() || ids.len() != items.len() {
            return Err(invalid(DUPLICATE));
        }
        Ok(Self {
            operation: operation.to_owned(),
            account: account.to_owned(),
            is_read,
            items,
            results: Vec::new(),
            stopped: None,
            credential_digest: None,
        })
    }

    /// Inspect the current call. Submit it once, using the batch's original credential.
    pub fn next_call(&self) -> Option<BatchCall<'_>> {
        if self.stopped.is_some() {
            return None;
        }
        let (message, request_id) = self.items.get(self.results.len())?;
        let mut params = json!({"accountId":self.account,"messageId":message});
        if let Some(is_read) = self.is_read {
            params["isRead"] = json!(is_read);
        }
        Some(BatchCall {
            operation: &self.operation,
            request_id,
            params,
        })
    }

    /// Prepare the current call and reject a changed credential before sending it.
    pub fn prepare_next(
        &mut self,
        token: &str,
        installation: &str,
    ) -> Result<Option<BridgeCall>, &'static str> {
        let Some(call) = self.next_call() else {
            return Ok(None);
        };
        validate_token(token)?;
        let digest = Sha256::digest(token.as_bytes()).into();
        if self
            .credential_digest
            .is_some_and(|original| original != digest)
        {
            return Err("MCP_BATCH_CREDENTIAL_CHANGED");
        }
        let prepared = prepare_call(
            token,
            installation,
            call.operation,
            call.request_id,
            &call.params,
        )?;
        self.credential_digest = Some(digest);
        Ok(Some(prepared))
    }

    /// Cancellation before submission leaves the current and later items not attempted.
    pub fn cancel(&mut self) {
        if self.next_call().is_some() {
            self.stopped = Some(CANCELLED.to_owned());
        }
    }

    /// Record the current call exactly once. Transport failures never prove a write failed.
    pub fn record(&mut self, reply: Result<BridgeReply, &str>) -> bool {
        if self.next_call().is_none() {
            return false;
        }
        let index = self.results.len();
        let (message, request) = &self.items[index];
        let mut item = json!({"messageId":message,"requestId":request,"providerConfirmed":false});
        match reply {
            Ok(reply)
                if reply.matches_call(&self.operation, request) && reply.value()["ok"] == false =>
            {
                let code = reply.value()["error"]["code"]
                    .as_str()
                    .unwrap_or(UNCONFIRMED);
                if !matches!(code, "NOT_FOUND" | "UNSUPPORTED_OPERATION") {
                    self.stopped = Some(code.to_owned());
                }
                item["state"] = json!(if matches!(
                    code,
                    "INTERNAL" | "UNAUTHENTICATED" | "WRITE_OUTCOME_UNCONFIRMED"
                ) {
                    "unknown"
                } else {
                    "failed"
                });
                item["errorCode"] = json!(code);
            }
            Ok(reply)
                if reply.matches_call(&self.operation, request)
                    && self.receipt_matches(&reply.value()["data"], index) =>
            {
                let row = &reply.value()["data"];
                for key in ["receiptId", "state", "providerConfirmed"] {
                    item[key] = row[key].clone();
                }
                if row["idempotentReplay"] == true {
                    item["idempotentReplay"] = json!(true);
                }
                if truthy(&row["errorCode"]) {
                    item["errorCode"] = row["errorCode"].clone();
                }
                if row["providerConfirmed"] == true && truthy(&row["undoOpId"]) {
                    item["undoOpId"] = row["undoOpId"].clone();
                }
                if row["state"] == "unknown" {
                    self.stopped = Some(UNCONFIRMED.to_owned());
                }
            }
            other => {
                let (state, code) = match other {
                    Err(
                        code @ ("PRIVATE_TOKEN_FILE_REQUIRED"
                        | "TOKEN_FILE_UNAVAILABLE"
                        | "REQUEST_TOO_LARGE"
                        | "MCP_BATCH_CREDENTIAL_CHANGED"),
                    ) => ("not_attempted", code),
                    Err(CANCELLED) => ("unknown", CANCELLED),
                    _ => ("unknown", UNCONFIRMED),
                };
                self.stopped = Some(code.to_owned());
                item["state"] = json!(state);
                item["errorCode"] = json!(code);
            }
        }
        self.results.push(item);
        true
    }

    fn receipt_matches(&self, row: &Value, index: usize) -> bool {
        let (message, request) = &self.items[index];
        row["accountId"] == self.account
            && row["messageId"] == message.as_str()
            && row["requestId"] == request.as_str()
            && row["operation"] == self.operation
            && row["receiptId"].as_str().is_some_and(uuid)
            && matches!(
                row["state"].as_str(),
                Some(
                    "pending" | "completed" | "failed" | "unknown" | "superseded" | "not_attempted"
                )
            )
            && row["providerConfirmed"].as_bool() == Some(row["state"] == "completed")
    }

    pub fn finish(mut self) -> Option<Value> {
        if self.next_call().is_some() {
            return None;
        }
        for (message, request) in &self.items[self.results.len()..] {
            self.results
                .push(json!({"messageId":message,"requestId":request,
                "state":"not_attempted","providerConfirmed":false}));
        }
        let confirmed = self
            .results
            .iter()
            .all(|row| row["providerConfirmed"] == true);
        Some(
            json!({"ok":true,"data":{"accountId":self.account,"operation":self.operation,
            "results":self.results,"stopped":self.stopped,"allProviderConfirmed":confirmed}}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify_reply;

    #[test]
    fn cross_call_error_is_unconfirmed_even_with_a_null_request_id() {
        let operation = "mail.archive";
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let other = "aaaaaaaa-bbbb-4ccc-8ddd-ffffffffffff";
        let mut batch = Batch::new(
            operation,
            &json!({"accountId":"alpha","items":[
                {"messageId":"m1","requestId":id}, {"messageId":"m2","requestId":other}
            ]}),
        )
        .ok()
        .unwrap();
        let reply = verify_reply(operation, id, other, 403, "application/json",
            br#"{"apiVersion":"1.0","ok":false,"requestId":null,"installationId":null,"error":{"code":"FORBIDDEN"}}"#);
        assert!(reply.is_ok());
        assert!(batch.record(reply));
        assert!(batch.next_call().is_none());
        let result = batch.finish().unwrap();
        assert_eq!(result["data"]["stopped"], UNCONFIRMED);
        assert_eq!(result["data"]["results"][0]["state"], "unknown");
        assert_eq!(result["data"]["results"][1]["state"], "not_attempted");
    }

    #[test]
    fn write_outcome_unconfirmed_error_is_recorded_as_unknown_and_stops_batch() {
        let operation = "mail.archive";
        let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let other = "aaaaaaaa-bbbb-4ccc-8ddd-ffffffffffff";
        let mut batch = Batch::new(
            operation,
            &json!({"accountId":"alpha","items":[
                {"messageId":"m1","requestId":id}, {"messageId":"m2","requestId":other}
            ]}),
        )
        .ok()
        .unwrap();
        let reply = verify_reply(
            operation,
            id,
            id,
            409,
            "application/json",
            br#"{"apiVersion":"1.0","ok":false,"requestId":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee","installationId":null,"error":{"code":"WRITE_OUTCOME_UNCONFIRMED"}}"#,
        );
        assert!(
            reply.is_ok(),
            "contract must accept WRITE_OUTCOME_UNCONFIRMED: {:?}",
            reply.err()
        );
        assert!(batch.record(reply));
        assert!(batch.next_call().is_none());
        let result = batch.finish().unwrap();
        assert_eq!(result["data"]["stopped"], UNCONFIRMED);
        assert_eq!(result["data"]["results"][0]["state"], "unknown");
        assert_eq!(result["data"]["results"][0]["errorCode"], UNCONFIRMED);
        assert_eq!(result["data"]["results"][1]["state"], "not_attempted");
    }
}
