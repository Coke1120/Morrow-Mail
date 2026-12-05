use std::collections::HashSet;

use serde_json::Value;

use crate::{js, Error};

pub fn request_id(value: &Value) -> Result<Option<&str>, Error> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .filter(|id| {
            (1..=100).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        .map(Some)
        .ok_or(Error::new(
            "attachment",
            "A valid attachment request id is required.",
        ))
}

pub fn message_id(params: &Value) -> &Value {
    let id = &params["messageId"];
    if js::truthy(id) {
        id
    } else {
        &params["emailId"]
    }
}

pub fn select<'a>(
    params: &Value,
    mailbox: &Value,
    attachments: &'a [Value],
    all: bool,
) -> Result<Option<Vec<&'a Value>>, Error> {
    let account = &params["accountId"];
    if js::truthy(account) && account != mailbox {
        return Err(Error::new(
            "attachment",
            "That attachment does not belong to this mailbox.",
        ));
    }
    let unique = |id: &str, zip: bool| {
        let mut matches = attachments.iter().filter(|item| {
            let value = item.get("id");
            (!zip || value.is_some_and(js::truthy))
                && value.map(js::string).unwrap_or_else(|| "undefined".into()) == id
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    };
    if !all {
        let id = &params["attachmentId"];
        if !id.is_null() && attachments.iter().any(Value::is_null) {
            return Err(Error::new(
                "attachment",
                "Cannot read properties of null (reading 'id')",
            ));
        }
        let picked = if id.is_null() {
            attachments.first()
        } else {
            unique(&js::string(id), false)
        };
        return Ok(picked
            .filter(|file| js::truthy(file))
            .map(|file| vec![file]));
    }
    let ids = &params["attachmentIds"];
    if ids.is_null() {
        return Ok(Some(
            attachments
                .iter()
                .filter(|item| js::truthy(&item["id"]))
                .collect(),
        ));
    }
    let mut seen = HashSet::new();
    let mut picked = Vec::new();
    for id in ids.as_array().into_iter().flatten().map(js::string) {
        if seen.insert(id.clone()) {
            picked.push(unique(&id, true).ok_or(Error::new("attachment",
                "An attachment changed or is no longer available. Reopen the message before saving its files."))?);
        }
    }
    Ok(Some(picked))
}
