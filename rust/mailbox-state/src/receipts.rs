use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Addresses have already been parsed using the SMTP envelope parser.
#[derive(Default, Deserialize, Serialize)]
pub struct Recipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}

#[derive(Deserialize)]
pub struct Rejection {
    pub address: String,
    pub status: Option<i32>,
}

#[derive(Serialize)]
pub struct Retry {
    #[serde(flatten)]
    pub recipients: Recipients,
    pub unresolved: Vec<String>,
}

pub fn complete(intended: &Recipients, accepted: &[String], rejected: &[String]) -> bool {
    let accepted: HashSet<_> = accepted.iter().map(|email| email.to_lowercase()).collect();
    let mut intended = intended
        .to
        .iter()
        .chain(&intended.cc)
        .chain(&intended.bcc)
        .peekable();
    rejected.is_empty()
        && intended.peek().is_some()
        && intended.all(|email| accepted.contains(&email.to_lowercase()))
}

pub fn retry(intended: &Recipients, accepted: &[String], rejected: &[String]) -> Retry {
    let accepted: HashSet<_> = accepted.iter().map(|email| email.to_lowercase()).collect();
    let wanted: HashSet<_> = rejected.iter().map(|email| email.to_lowercase()).collect();
    let mut selected = HashSet::new();
    let mut filter = |addresses: &[String]| {
        addresses
            .iter()
            .filter(|address| {
                let key = address.to_lowercase();
                wanted.contains(&key) && !accepted.contains(&key) && selected.insert(key)
            })
            .cloned()
            .collect()
    };
    let recipients = Recipients {
        to: filter(&intended.to),
        cc: filter(&intended.cc),
        bcc: filter(&intended.bcc),
    };
    let unresolved = rejected
        .iter()
        .filter(|email| !selected.contains(&email.to_lowercase()))
        .cloned()
        .collect();
    Retry {
        recipients,
        unresolved,
    }
}

pub fn summary(accepted: &[String], rejected: &[String], details: &[Rejection]) -> String {
    let accepted = if accepted.is_empty() {
        "some recipients".into()
    } else {
        accepted.join(", ")
    };
    let rejected = rejected
        .iter()
        .map(|email| {
            details
                .iter()
                .find(|detail| detail.address == *email)
                .and_then(|detail| detail.status)
                .filter(|status| *status != 0)
                .map_or_else(|| email.clone(), |status| format!("{email} ({status})"))
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("Partly sent. SMTP accepted: {accepted}; rejected: {rejected}. Accepted recipients will not be resent automatically. Recover a draft for rejected recipients from Scheduled delivery review.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_or_conflicting_smtp_receipts_never_authorize_full_submission() {
        let intended = Recipients {
            to: vec!["A@example.invalid".into()],
            cc: vec![],
            bcc: vec!["hidden@example.invalid".into()],
        };
        let accepted = vec!["a@example.invalid".into(), "Hidden@example.invalid".into()];
        assert!(complete(&intended, &accepted, &[]));
        assert!(!complete(&intended, &accepted[..1], &[]));
        assert!(!complete(
            &intended,
            &accepted,
            &["a@example.invalid".into()]
        ));
        assert!(!complete(&Recipients::default(), &accepted, &[]));
    }
}
