use crate::{
    js_space,
    provider::{is_rate_limit, ErrorEvidence},
};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

pub fn search_error_code<'a>(error: &ErrorEvidence<'a>) -> &'a str {
    if is_rate_limit(error) {
        return "rate_limit";
    }
    let text = error.text().to_ascii_lowercase();
    let contains = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if contains(&[
        "nonexistent",
        "does not exist",
        "unknown mailbox",
        "mailbox doesn't exist",
        "trycreate",
    ]) {
        "mailbox_missing"
    } else if matches!(error.response_status, "NO" | "BAD")
        || contains(&["unsupported", "not supported", "unknown command"])
    {
        "search_unsupported"
    } else {
        error.code
    }
}

pub fn error_message(error: &ErrorEvidence<'_>, secret: &str, yahoo_auth: bool) -> String {
    let mut message = [
        error.message,
        error.response_text,
        error.response,
        error.server_response_code,
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    if !secret.is_empty() {
        message = message.replace(secret, "");
    }
    let compact = || {
        let text = message
            .split(js_space)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        String::from_utf16_lossy(&text.encode_utf16().take(280).collect::<Vec<_>>())
    };
    if matches!(
        error.code,
        "needs_auth"
            | "oauth_refresh_unavailable"
            | "oauth_refresh_response"
            | "oauth_configuration"
            | "oauth_not_ready"
    ) {
        return compact();
    }
    let lower = message.to_ascii_lowercase();
    let contains = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if error.authentication_failed
        || contains(&[
            "auth",
            "invalid credentials",
            "login failed",
            "535",
            "invalid login",
        ])
    {
        return if yahoo_auth {
            "Yahoo rejected the password. Generate an app password in Yahoo Account Security (Generate app password) and paste it here. The regular account password is rejected."
        } else {
            "The server rejected the credentials. Gmail/iCloud need an app password, or use Google/Microsoft OAuth. Outlook.com has mostly turned off password sign-in."
        }.into();
    }
    if contains(&["enotfound", "eai_again", "getaddrinfo"]) {
        return "The mail server address could not be found.".into();
    }
    if contains(&["certificate", "self signed", "unable_to_verify"]) {
        return "The server certificate could not be verified.".into();
    }
    if contains(&[
        "timeout",
        "etimedout",
        "econnreset",
        "econnrefused",
        "greeting",
    ]) {
        return "Could not reach the mail server.".into();
    }
    let text = compact();
    if text.is_empty() {
        "The mail server refused the connection.".into()
    } else {
        text
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    Replied,
    Forwarded,
}

impl Disposition {
    fn flag(self) -> &'static str {
        match self {
            Self::Replied => "\\Answered",
            Self::Forwarded => "$Forwarded",
        }
    }

    pub fn observed(self, flags: Option<&[&str]>) -> Option<bool> {
        flags.map(|flags| {
            flags
                .iter()
                .any(|flag| flag.eq_ignore_ascii_case(self.flag()))
        })
    }
}

/// The host verifies account, path, UIDVALIDITY and UID under its mailbox lock.
pub fn disposition_flag<'a>(
    kind: Option<Disposition>,
    writable_persistent_imap: bool,
    permanent: Option<&[&'a str]>,
) -> Option<&'a str> {
    let kind = kind.filter(|_| writable_persistent_imap)?;
    let permanent = permanent?;
    permanent
        .iter()
        .copied()
        .find(|flag| flag.eq_ignore_ascii_case(kind.flag()))
        .or_else(|| {
            (matches!(kind, Disposition::Forwarded) && permanent.contains(&"\\*"))
                .then(|| kind.flag())
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DispositionState {
    Stored,
    Unsupported,
    Missing,
    Pending,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BeforeStore {
    AddFlag,
    Finished(DispositionState),
}

/// A present FETCH row can still lack a flags set.
pub fn before_disposition_store(
    kind: Disposition,
    current: Option<Option<&[&str]>>,
    read_only: bool,
) -> BeforeStore {
    use DispositionState::*;
    match current {
        None => BeforeStore::Finished(Missing),
        Some(_) if read_only => BeforeStore::Finished(Unsupported),
        Some(flags) if kind.observed(flags) == Some(true) => BeforeStore::Finished(Stored),
        Some(_) => BeforeStore::AddFlag,
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StoreResult {
    ReadBack,
    Finished(DispositionState),
}

pub fn disposition_store_result(changed: bool, unusable: bool) -> StoreResult {
    use DispositionState::*;
    if changed {
        StoreResult::ReadBack
    } else if unusable {
        StoreResult::Finished(Pending)
    } else {
        StoreResult::Finished(Unsupported)
    }
}

pub fn after_disposition_store(
    kind: Disposition,
    after: Option<Option<&[&str]>>,
) -> DispositionState {
    use DispositionState::*;
    match after {
        None => Missing,
        Some(flags) if kind.observed(flags) == Some(true) => Stored,
        Some(_) => Unsupported,
    }
}

pub fn visible_disposition(observed: Option<bool>, confirmed_local: bool) -> Option<bool> {
    if confirmed_local {
        Some(true)
    } else {
        observed
    }
}

pub fn settle_disposition(state: &str, now_ms: i64) -> (DispositionState, i64) {
    use DispositionState::*;
    match state {
        "stored" => (Stored, 0),
        "unsupported" => (Unsupported, 0),
        "missing" => (Missing, 0),
        _ => (Pending, now_ms.saturating_add(300_000)),
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct SelectionError {
    pub code: &'static str,
    pub message: &'static str,
    #[serde(rename = "operationIssued")]
    pub operation_issued: bool,
}

#[derive(Debug)]
pub struct Selection {
    observed: bool,
    not_sticky: bool,
}

impl Selection {
    pub fn new(has_exec: bool) -> Result<Self, SelectionError> {
        if !has_exec {
            return Err(copy_unsupported(
                "This IMAP transport cannot prove persistent UID selection responses.",
            ));
        }
        Ok(Self {
            observed: false,
            not_sticky: false,
        })
    }

    pub fn command(&mut self, command: &str) -> Option<SelectionResponses<'_>> {
        if !matches!(command.to_uppercase().as_str(), "SELECT" | "EXAMINE") {
            return None;
        }
        self.observed = true;
        Some(SelectionResponses(self))
    }

    pub fn finish(self, mailbox_not_sticky: bool) -> Result<(), SelectionError> {
        if !self.observed || self.not_sticky || mailbox_not_sticky {
            return Err(copy_unsupported("This folder does not prove persistent UIDs (UIDNOTSTICKY or unobserved selection). Copy was not uploaded."));
        }
        Ok(())
    }
}

pub struct SelectionResponses<'a>(&'a mut Selection);

impl SelectionResponses<'_> {
    /// Supply the first section value of the first attribute. Untagged input
    /// is inspected only for OK, NO and BAD, just like the host wrapper.
    pub fn observe(&mut self, untagged: Option<&str>, first_section_value: Option<&str>) {
        if matches!(untagged, None | Some("OK" | "NO" | "BAD"))
            && first_section_value.is_some_and(|s| s.to_uppercase() == "UIDNOTSTICKY")
        {
            self.0.not_sticky = true;
        }
    }
}

fn copy_unsupported(message: &'static str) -> SelectionError {
    SelectionError {
        code: "copy_unsupported",
        message,
        operation_issued: false,
    }
}

/// UID FETCH list, preserving order and duplicates supplied by the caller.
pub fn uid_list(uids: &[NonZeroU32]) -> Option<String> {
    (!uids.is_empty()).then(|| {
        uids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    })
}

/// The warm-folder UID SEARCH uses a cursor followed by an open end.
pub fn uid_after(cursor: u32) -> Option<String> {
    cursor.checked_add(1).map(|start| format!("{start}:*"))
}
