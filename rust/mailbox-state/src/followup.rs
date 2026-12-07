use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub id: String,
    pub account_id: String,
    /// Canonical RFC Message-ID, or empty when invalid.
    pub message_id: String,
    pub recipient: String,
    pub sent_at: Option<f64>,
    pub imap_local: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Automatic,
    Ordinary,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    pub kind: EvidenceKind,
    pub from: Option<String>,
    pub parent: Option<String>,
    pub received_at: Option<f64>,
    #[serde(default)]
    pub mime_verified: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub id: String,
    pub account_id: String,
    /// The parsed, normalized single From address.
    pub from: String,
    pub in_reply_to: String,
    pub role: Option<String>,
    pub draft: bool,
    pub confirmed: bool,
    pub report: bool,
    pub requires_mime_proof: bool,
    pub evidence: Option<Evidence>,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    None,
    Unverified,
    Answered,
}

#[derive(Serialize)]
pub struct Review<'a> {
    pub state: Reply,
    pub reply_id: Option<&'a str>,
}

/// A same-thread or same-subject message is insufficient evidence of a reply.
pub fn review<'a>(source: &Source, candidates: &'a [Candidate], own: &[String]) -> Review<'a> {
    let mut result = Review {
        state: Reply::None,
        reply_id: None,
    };
    let Some(sent_at) = source.sent_at.filter(|time| time.is_finite()) else {
        return result;
    };
    if source.message_id.is_empty()
        || source.recipient.is_empty()
        || own.contains(&source.recipient)
    {
        return result;
    }
    // IMAP INTERNALDATE rounds the confirmed local delivery time to seconds.
    let sent_at = if source.imap_local {
        (sent_at / 1000.0).floor() * 1000.0
    } else {
        sent_at
    };
    for row in candidates {
        let evidence = row.evidence.as_ref();
        let from = evidence
            .and_then(|proof| proof.from.as_deref())
            .filter(|from| !from.is_empty())
            .unwrap_or(&row.from);
        if row.account_id != source.account_id
            || row.id == source.id
            || row.draft
            || matches!(
                row.role.as_deref(),
                Some("sentitems" | "drafts" | "deleteditems" | "junkemail")
            )
            || !row.confirmed
            || row.in_reply_to != source.message_id
            || from != source.recipient
            || evidence.is_some_and(|proof| matches!(proof.kind, EvidenceKind::Automatic))
            || row.report
        {
            continue;
        }
        let time = evidence
            .and_then(|proof| proof.received_at)
            .filter(|time| time.is_finite());
        if time.is_some_and(|time| time < sent_at) {
            continue;
        }
        if evidence.is_some_and(|proof| {
            matches!(proof.kind, EvidenceKind::Ordinary)
                && proof.parent.as_deref() == Some(source.message_id.as_str())
                && time.is_some()
                && (!row.requires_mime_proof || proof.mime_verified)
        }) {
            return Review {
                state: Reply::Answered,
                reply_id: Some(&row.id),
            };
        }
        result.state = Reply::Unverified;
    }
    result
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reminder {
    Cleared,
    Waiting,
    Due,
    Check,
}

/// Use absolute epoch milliseconds. Time zones belong to date input, not comparisons.
pub fn reminder(
    due_at: i64,
    now: i64,
    reply: Reply,
    candidate_count: usize,
    covered: bool,
) -> Reminder {
    if reply == Reply::Answered {
        Reminder::Cleared
    } else if due_at > now {
        Reminder::Waiting
    } else if reply == Reply::None && candidate_count != 201 && covered {
        Reminder::Due
    } else {
        Reminder::Check
    }
}

pub fn is_future_deadline(due_at: i64, now: i64) -> bool {
    (1..253_402_300_800_000).contains(&due_at) && due_at > now
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn future_deadline_excludes_the_current_time_and_out_of_range_dates() {
        for (due, now) in [(0, -1), (-1, -2), (1, 1), (253_402_300_800_000, 0)] {
            assert!(!is_future_deadline(due, now));
        }
        assert!(is_future_deadline(253_402_300_799_999, 0));
    }
}
