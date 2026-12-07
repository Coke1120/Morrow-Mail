//! Trim already fetched Agent context using JavaScript's UTF-16 limits.

use crate::{js, Error};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Serialize)]
pub struct ProfileLimits {
    pub sent: usize,
    pub inbox: usize,
}

pub fn profile_limits(mode: &Value) -> ProfileLimits {
    if mode == "rebuild" {
        ProfileLimits { sent: 16, inbox: 8 }
    } else {
        ProfileLimits { sent: 8, inbox: 4 }
    }
}

#[derive(Serialize)]
pub struct ProfileMessage {
    pub id: Value,
    pub from: Value,
    pub subject: Value,
    pub snippet: Vec<u16>,
    pub date: Value,
    pub folder: &'static str,
    pub voice: bool,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSample {
    pub messages: Vec<ProfileMessage>,
    pub sent_count: usize,
    pub inbox_count: usize,
}

/// Takes rows fetched with `profile_limits`. The fallback is used for an empty cache result.
pub fn profile_sample(
    mode: &Value,
    sent: &[Value],
    inbox: &[Value],
    fallback: &[Value],
) -> ProfileSample {
    let limits = profile_limits(mode);
    let cap = limits.sent + limits.inbox;
    let inbox = if sent.is_empty() && inbox.is_empty() {
        fallback
    } else {
        inbox
    };
    let empty = json!("");
    let mut messages = Vec::new();
    for (row, folder) in sent
        .iter()
        .map(|row| (row, "sent"))
        .chain(inbox.iter().map(|row| (row, "inbox")))
    {
        // The host maps the fetched batch before clipping the combined result.
        let Ok(snippet) = js::text(&row["snippet"]) else {
            return ProfileSample::default();
        };
        if messages.len() < cap {
            messages.push(ProfileMessage {
                id: js::or(&row["id"], &empty).clone(),
                from: js::or(&row["from"], &empty).clone(),
                subject: js::or(&row["subject"], &empty).clone(),
                snippet: js::units(&snippet, 280),
                date: js::or(&row["date"], &empty).clone(),
                folder,
                voice: folder == "sent",
            });
        }
    }
    let sent_count = sent.len().min(cap);
    let inbox_count = messages.len() - sent_count;
    ProfileSample {
        messages,
        sent_count,
        inbox_count,
    }
}

#[derive(Clone, Copy)]
pub enum Prompt {
    Question,
    Draft,
}

impl Prompt {
    pub fn inbox_limit(self) -> usize {
        match self {
            Self::Question => 8,
            Self::Draft => 4,
        }
    }
}

#[derive(Serialize)]
pub struct PromptMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub from: Vec<u16>,
    pub subject: Vec<u16>,
    pub snippet: Vec<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<Vec<u16>>,
}

pub fn prompt_mail(prompt: Prompt, rows: &[Value]) -> Result<Vec<PromptMessage>, Error> {
    rows.iter()
        .map(|row| {
            if row.is_null() {
                let property = match prompt {
                    Prompt::Question => "from",
                    Prompt::Draft => "id",
                };
                return Err(Error::new(format!(
                    "Cannot read properties of null (reading '{property}')"
                )));
            }
            Ok(PromptMessage {
                id: match prompt {
                    Prompt::Question => None,
                    Prompt::Draft => row.get("id").cloned(),
                },
                from: js::clip(&row["from"], 120)?,
                subject: js::clip(&row["subject"], 160)?,
                snippet: js::clip(&row["snippet"], 180)?,
                date: match prompt {
                    Prompt::Question => Some(js::clip(&row["date"], 40)?),
                    Prompt::Draft => None,
                },
            })
        })
        .collect()
}

#[derive(Serialize)]
pub struct Event {
    pub title: Vec<u16>,
    pub start: Vec<u16>,
    pub end: Vec<u16>,
    pub location: Vec<u16>,
}

pub fn calendar_events(events: &Value) -> Result<Vec<Event>, Error> {
    let mut result = Vec::new();
    for event in js::list(events).iter().take(20) {
        let event = Event {
            title: js::clip(&event["title"], 160)?,
            start: js::clip(&event["start"], 40)?,
            end: js::clip(&event["end"], 40)?,
            location: js::clip(&event["location"], 160)?,
        };
        if !event.title.is_empty() || !event.start.is_empty() {
            result.push(event);
        }
    }
    Ok(result)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationItem {
    pub message_id: Vec<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub account_id: Vec<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub thread_id: Vec<u16>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyObservation<'a> {
    pub kind: &'static str,
    pub action: &'a str,
    pub begun_at: f64,
    pub items: Vec<ObservationItem>,
    pub source: &'static str,
}

/// Only user-originated reply observations can accompany a reviewed send.
pub fn reply_observation(input: &Value) -> Result<Option<ReplyObservation<'_>>, Error> {
    if !input.is_object()
        || input["automatic"] == true
        || matches!(
            js::text(&input["source"])?.as_str(),
            "learned" | "automatic"
        )
        || input["kind"] != "action"
    {
        return Ok(None);
    }
    let Some(action @ ("reply" | "reply-all")) = input["action"].as_str() else {
        return Ok(None);
    };
    let begun_at = js::number(input.get("begunAt"))?;
    if !begun_at.is_finite() {
        return Ok(None);
    }
    let mut items = Vec::new();
    for row in js::list(&input["items"])
        .iter()
        .filter(|row| js::object(row))
        .take(40)
    {
        let message_id = js::clip(&row["messageId"], 120)?;
        if !message_id.is_empty() {
            items.push(ObservationItem {
                message_id,
                account_id: js::clip(&row["accountId"], 120)?,
                from: js::units(&js::text(&row["from"])?, 200),
                thread_id: js::clip(&row["threadId"], 120)?,
            });
        }
    }
    Ok((!items.is_empty()).then_some(ReplyObservation {
        kind: "action",
        action,
        begun_at,
        items,
        source: "user",
    }))
}
