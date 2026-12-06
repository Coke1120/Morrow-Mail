#![forbid(unsafe_code)]
//! Pure calendar transformations. Transport, provider grants and writes belong to the caller.
//! Calendar date inputs use ISO dates and timestamps. The iCalendar functions handle
//! VEVENT properties; CalDAV mapping starts with decoded multistatus fields.

mod dates;
mod error;
mod ics;
mod js;
mod provider;

pub use error::{provider_error, update_error, Error};
pub use ics::{build_ics, caldav_event, parse_ics, CalDavEvent, CalDavResource, Event, Property};
pub use provider::{
    create_event_body, google_event_body, graph_event_body, normalize_calendar,
    normalize_google_event, normalize_graph_event, write_event, NormalizedEvent, Provider,
};
use serde::{Deserialize, Serialize};

/// Validate the pagination token accepted by the Google Calendar list endpoints.
pub fn page_token(value: &serde_json::Value) -> String {
    let token = js::string_or_empty(value);
    if !token.is_empty()
        && token.len() <= 512
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        token
    } else {
        String::new()
    }
}

/// Normalize the same inclusive/exclusive query bounds as the Node sidecar.
pub fn month_window(start: &str, end: &str) -> Option<[String; 2]> {
    dates::bounds(start, end, 62 * 24 * 60 * 60 * 1000).map(|(start, end)| [start, end])
}

/// An opaque incremental-sync cursor. Keep it separate from the URL-safe page token.
pub fn sync_token(value: &str) -> Option<&str> {
    (!value.is_empty() && value.len() <= 8192 && !value.chars().any(char::is_control))
        .then_some(value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Rsvp {
    NeedsAction,
    Accepted,
    Tentative,
    Declined,
    Delegated,
}

/// Canonical RSVP values shared by Google, Graph and iCalendar.
impl Rsvp {
    pub fn parse(provider: Provider, response: &str) -> Option<Self> {
        use Rsvp::*;
        Some(match (provider, response.to_ascii_lowercase().as_str()) {
            (Provider::Google, "needsaction")
            | (Provider::Graph, "none" | "notresponded")
            | (Provider::CalDav, "needs-action") => NeedsAction,
            (_, "accepted") => Accepted,
            (Provider::Graph, "tentativelyaccepted")
            | (Provider::Google | Provider::CalDav, "tentative") => Tentative,
            (_, "declined") => Declined,
            (Provider::CalDav, "delegated") => Delegated,
            _ => return None,
        })
    }

    pub fn wire(self, provider: Provider) -> Option<&'static str> {
        use Rsvp::*;
        Some(match (provider, self) {
            (Provider::Google, NeedsAction) => "needsAction",
            (Provider::Graph, NeedsAction) => "notResponded",
            (Provider::CalDav, NeedsAction) => "NEEDS-ACTION",
            (Provider::Graph, Tentative) => "tentativelyAccepted",
            (Provider::Google, Tentative) => "tentative",
            (Provider::CalDav, Tentative) => "TENTATIVE",
            (Provider::CalDav, Accepted) => "ACCEPTED",
            (Provider::CalDav, Declined) => "DECLINED",
            (Provider::CalDav, Delegated) => "DELEGATED",
            (_, Accepted) => "accepted",
            (_, Declined) => "declined",
            (_, Delegated) => return None,
        })
    }
}
