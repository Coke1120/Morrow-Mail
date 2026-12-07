//! Scheduled-send state machine. Persist each transition atomically before using its result.

use crate::{drafts::valid_idempotency_key, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const MISSING: Error = Error::new("not-found", "That scheduled send is gone.");
const SENDING: Error = Error::new(
    "sending",
    "Delivery has started. It can no longer be canceled or edited. Check Sent before retrying.",
);
const STALE: Error = Error::new(
    "conflict",
    "That scheduled delivery attempt is no longer current.",
);
const ACCEPTED: &str = "SMTP accepted this message. If filing was interrupted, check Sent before recovering a copy. It will not send again automatically.";
const INTERRUPTED: &str = "Delivery was interrupted and may have reached the recipient. Check Sent before recovering a copy; it will not resend automatically.";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Pending,
    Sending,
    Failed,
    Unknown,
    Sent,
    Partial,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub id: String,
    pub account_id: String,
    pub payload_json: String,
    pub send_at: i64,
    #[serde(default)]
    pub status: Status,
    pub message_id: Option<String>,
    pub receipt_json: Option<String>,
    #[serde(default, deserialize_with = "empty_error")]
    pub error: String,
    pub created_at: i64,
}

fn empty_error<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<String, D::Error> {
    Option::<String>::deserialize(input).map(Option::unwrap_or_default)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub message_id: String,
    pub accepted: Vec<String>,
    pub rejected: Vec<String>,
    pub rejection_details: Vec<Rejection>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Rejection {
    pub address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl Receipt {
    fn partial(&self) -> bool {
        !self.rejected.is_empty()
    }

    fn summary(&self) -> String {
        let accepted = if self.accepted.is_empty() {
            "some recipients".into()
        } else {
            self.accepted.join(", ")
        };
        let rejected = self
            .rejected
            .iter()
            .map(|address| {
                match self
                    .rejection_details
                    .iter()
                    .find(|item| item.address == *address)
                    .and_then(|item| item.status)
                {
                    Some(status) if status != 0 => format!("{address} ({status})"),
                    _ => address.clone(),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("Partly sent. SMTP accepted: {accepted}; rejected: {rejected}. Accepted recipients will not be resent automatically. Recover a draft for rejected recipients from Scheduled delivery review.")
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Claim<'a> {
    pub attempt: u64,
    pub snapshot: &'a Snapshot,
}

#[derive(Debug, Serialize)]
pub struct Cancellation {
    pub id: String,
    pub snapshot: Snapshot,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Failure {
    KnownUnsent,
    Uncertain,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Enqueue {
    pub caller: String,
    pub id: String,
    pub account_id: String,
    pub send_at: i64,
    pub created_at: i64,
    pub idempotency_key: String,
    pub payload_json: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteResult {
    pub id: String,
    pub replay: bool,
}

#[derive(Deserialize, Serialize)]
struct WriteProof {
    id: String,
    content_hash: [u8; 32],
    send_at: i64,
}

#[derive(Deserialize, Serialize)]
struct Row {
    snapshot: Snapshot,
    attempt: Option<u64>,
    accepted: bool,
}

/// Serializable state for a single caller-owned queue. Load only its committed snapshot.
#[derive(Default, Deserialize, Serialize)]
pub struct Queue {
    rows: BTreeMap<String, Row>,
    writes: BTreeMap<String, BTreeMap<String, WriteProof>>,
    attempt_sequence: u64,
}

impl Queue {
    pub fn get(&self, id: &str) -> Option<&Snapshot> {
        self.rows.get(id).map(|row| &row.snapshot)
    }

    pub fn insert(&mut self, mut snapshot: Snapshot) -> Result<&Snapshot> {
        if snapshot.id.is_empty()
            || snapshot.account_id.is_empty()
            || !serde_json::from_str::<Value>(&snapshot.payload_json)
                .is_ok_and(|payload| payload.is_object())
            || snapshot.status == Status::Sending
        {
            return Err(Error::invalid("That scheduled send is not valid."));
        }
        let id = snapshot.id.clone();
        if self.rows.contains_key(&id)
            || self
                .writes
                .values()
                .flatten()
                .any(|(_, write)| write.id == id)
        {
            return Err(Error::new(
                "conflict",
                "That scheduled send is already queued.",
            ));
        }

        snapshot.message_id = snapshot.message_id.filter(|id| !id.is_empty());
        snapshot.receipt_json = snapshot.receipt_json.filter(|raw| !raw.is_empty());
        if let Some(raw) = &snapshot.receipt_json {
            let receipt: Value = serde_json::from_str(raw)
                .map_err(|_| Error::invalid("That delivery receipt is not valid."))?;
            if matches!(snapshot.status, Status::Pending | Status::Failed)
                && ["accepted", "rejected"]
                    .iter()
                    .any(|key| receipt[key].as_array().is_some_and(|list| !list.is_empty()))
            {
                return Err(Error::invalid(
                    "A recorded delivery outcome cannot be queued for retry.",
                ));
            }
        }
        if snapshot.status == Status::Pending {
            snapshot.error.clear();
        } else if snapshot.error.is_empty() {
            snapshot.error = "Check this delivery before retrying.".into();
        }

        Ok(&self
            .rows
            .entry(id)
            .or_insert(Row {
                snapshot,
                attempt: None,
                accepted: false,
            })
            .snapshot)
    }

    pub fn enqueue(&mut self, request: Enqueue) -> Result<WriteResult> {
        let Enqueue {
            caller,
            id,
            account_id,
            send_at,
            created_at,
            idempotency_key,
            payload_json,
        } = request;
        if caller.is_empty() || account_id.is_empty() {
            return Err(Error::invalid(
                "Choose a caller and mailbox for this scheduled send.",
            ));
        }
        if !valid_idempotency_key(&idempotency_key) {
            return Err(Error::new(
                "INVALID_REQUEST",
                "That idempotency key is not valid.",
            ));
        }
        let payload: Value = serde_json::from_str(&payload_json)
            .ok()
            .filter(Value::is_object)
            .ok_or(Error::invalid("That scheduled send is not valid."))?;
        let content = serde_json::to_vec(&(&account_id, &payload))
            .expect("serializing parsed scheduled JSON cannot fail");
        let content_hash = Sha256::digest(content).into();
        if let Some(prior) = self
            .writes
            .get(&caller)
            .and_then(|keys| keys.get(&idempotency_key))
        {
            if prior.content_hash != content_hash || prior.send_at != send_at {
                return Err(Error::new(
                    "INVALID_REQUEST",
                    "That idempotency key already has different scheduled content.",
                ));
            }
            return Ok(WriteResult {
                id: prior.id.clone(),
                replay: true,
            });
        }

        self.insert(Snapshot {
            id: id.clone(),
            account_id,
            payload_json,
            send_at,
            created_at,
            status: Status::Pending,
            message_id: None,
            receipt_json: None,
            error: String::new(),
        })?;
        self.writes.entry(caller).or_default().insert(
            idempotency_key,
            WriteProof {
                id: id.clone(),
                content_hash,
                send_at,
            },
        );
        Ok(WriteResult { id, replay: false })
    }

    pub fn due(&self, now: i64) -> Vec<&Snapshot> {
        let mut due: Vec<_> = self
            .rows
            .values()
            .map(|row| &row.snapshot)
            .filter(|row| row.status == Status::Pending && row.send_at <= now)
            .collect();
        due.sort_by_key(|row| (row.send_at, row.created_at, &row.id));
        due
    }

    pub fn claim(
        &mut self,
        id: &str,
        now: i64,
        candidate_message_id: &str,
    ) -> Result<Option<Claim<'_>>> {
        let Some(row) = self.rows.get_mut(id) else {
            return Ok(None);
        };
        if row.snapshot.status != Status::Pending || row.snapshot.send_at > now {
            return Ok(None);
        }
        let message_id = row
            .snapshot
            .message_id
            .as_deref()
            .unwrap_or(candidate_message_id);
        if message_id.is_empty()
            || message_id
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(Error::invalid(
                "That scheduled send needs a valid Message-ID.",
            ));
        }
        let attempt = self.attempt_sequence.checked_add(1).ok_or(Error::new(
            "conflict",
            "No scheduled delivery attempt numbers remain.",
        ))?;
        self.attempt_sequence = attempt;
        if row.snapshot.message_id.is_none() {
            row.snapshot.message_id = Some(message_id.to_owned());
        }
        row.snapshot.status = Status::Sending;
        row.snapshot.error.clear();
        row.attempt = Some(attempt);
        row.accepted = false;
        Ok(Some(Claim {
            attempt,
            snapshot: &row.snapshot,
        }))
    }

    pub fn accept(
        &mut self,
        id: &str,
        attempt: u64,
        message_id: &str,
        receipt: Option<&Receipt>,
    ) -> Result<bool> {
        let row = self.current(id, attempt, receipt)?;
        if row.snapshot.message_id.as_deref() != Some(message_id) {
            return Err(STALE);
        }
        let json = receipt_json(receipt);
        if row.accepted && row.snapshot.receipt_json == json {
            return Ok(true);
        }
        if row.snapshot.status != Status::Sending {
            return Err(STALE);
        }

        if let Some(partial) = receipt.filter(|r| r.partial()) {
            row.snapshot.status = Status::Partial;
            row.snapshot.error = partial.summary();
        } else {
            row.snapshot.status = Status::Sent;
            row.snapshot.error = ACCEPTED.into();
        }
        row.snapshot.receipt_json = json;
        row.accepted = true;
        Ok(true)
    }

    pub fn fail(
        &mut self,
        id: &str,
        attempt: u64,
        failure: Failure,
        message: &str,
        receipt: Option<&Receipt>,
    ) -> Result<()> {
        let row = self.current(id, attempt, receipt)?;
        if row.snapshot.status != Status::Sending {
            return Err(STALE);
        }

        let (status, error) = if let Some(partial) = receipt.filter(|r| r.partial()) {
            (Status::Partial, partial.summary())
        } else if matches!(failure, Failure::Uncertain)
            || receipt.is_some_and(|r| !r.accepted.is_empty())
        {
            (Status::Unknown, format!("Delivery could not be confirmed. Check Sent before recovering a copy; it will not resend automatically. {message}"))
        } else {
            let reason = if message.is_empty() {
                "The send was refused."
            } else {
                message
            };
            (Status::Failed, format!("Not sent. {reason}"))
        };
        row.snapshot.status = status;
        row.snapshot.error = error;
        row.snapshot.receipt_json = receipt_json(receipt);
        Ok(())
    }

    fn current(&mut self, id: &str, attempt: u64, receipt: Option<&Receipt>) -> Result<&mut Row> {
        let row = self.rows.get_mut(id).ok_or(MISSING)?;
        if row.attempt != Some(attempt)
            || receipt.is_some_and(|r| row.snapshot.message_id.as_deref() != Some(&r.message_id))
        {
            return Err(STALE);
        }
        Ok(row)
    }

    pub fn recover(&mut self) {
        for row in self
            .rows
            .values_mut()
            .filter(|row| row.snapshot.status == Status::Sending)
        {
            row.snapshot.status = Status::Unknown;
            row.snapshot.error = INTERRUPTED.into();
        }
    }

    /// Reschedule pending work or explicitly retry a known-unsent failure.
    pub fn set_send_at(&mut self, id: &str, send_at: i64) -> bool {
        let Some(row) = self.rows.get_mut(id) else {
            return false;
        };
        if !matches!(row.snapshot.status, Status::Pending | Status::Failed) {
            return false;
        }
        row.snapshot.status = Status::Pending;
        row.snapshot.send_at = send_at;
        row.snapshot.error.clear();
        true
    }

    pub fn cancel(&mut self, id: &str) -> Result<Cancellation> {
        let row = self.rows.get(id).ok_or(MISSING)?;
        if row.snapshot.status == Status::Sending {
            return Err(SENDING);
        }
        let snapshot = self.rows.remove(id).ok_or(MISSING)?.snapshot;
        Ok(Cancellation {
            id: id.to_owned(),
            snapshot,
        })
    }
}

fn receipt_json(receipt: Option<&Receipt>) -> Option<String> {
    receipt.map(|receipt| {
        serde_json::to_string(receipt).expect("delivery receipt contains strings and integers")
    })
}
