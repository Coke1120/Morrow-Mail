use super::{text_value, unique_text, ROW_CAP};
use crate::{js, Error};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const FIELDS: [&str; 3] = ["displayNames", "nicknames", "orgs"];
const ID_CAP: usize = 80;
const WEAK: &[&str] = &[
    "me", "my", "i", "hi", "hey", "hiya", "yo", "ok", "okay", "the", "and", "you", "mr", "ms",
    "mrs", "dr", "re", "fw", "fwd", "cc", "to", "from",
];
static PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{P}+").expect("punctuation"));
static SLUG_SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").expect("slug separator"));
static ANGLED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<([^<>]+)>").expect("address brackets"));

fn weak_nickname(value: &str) -> bool {
    let text = js::trim(value).to_lowercase();
    let no_punctuation = PUNCTUATION.replace_all(&text, "");
    let compact: String = no_punctuation
        .chars()
        .filter(|ch| !js::whitespace(*ch))
        .collect();
    compact.chars().count() <= 2
        || WEAK.contains(&text.as_str())
        || WEAK.contains(&compact.as_str())
}

pub fn is_weak_nickname(value: &Value) -> Result<bool, Error> {
    Ok(weak_nickname(&js::text(value)?))
}

fn slug(value: &[u16]) -> String {
    let text = String::from_utf16_lossy(value);
    SLUG_SEPARATOR
        .replace_all(&js::trim(&text).to_lowercase(), "-")
        .trim_matches('-')
        .to_owned()
}

fn row_id(field: &str, slug: &str, taken: &HashSet<Vec<u16>>) -> Vec<u16> {
    let base = format!("identity:{field}:{slug}");
    let first = js::units(&base, ID_CAP);
    if !taken.contains(&first) {
        return first;
    }
    for n in 2..100 {
        let suffix = format!("-{n}");
        let mut candidate = js::units(&base, ID_CAP - suffix.len());
        candidate.extend(suffix.encode_utf16());
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    first
}

#[derive(Serialize)]
pub struct IdentityRow {
    pub id: Vec<u16>,
    pub value: Vec<u16>,
    pub source: &'static str,
}

fn identity_rows(
    prior: &Value,
    parsed: &Value,
    field: &str,
    complete: bool,
) -> Result<Vec<IdentityRow>, Error> {
    if !complete {
        let mut rows = Vec::new();
        for row in js::list(&prior[field]).iter().take(ROW_CAP) {
            let id = js::units(&js::text(&row["id"])?, usize::MAX);
            let value = text_value(row, 80)?;
            if !id.is_empty() && !value.is_empty() {
                rows.push(IdentityRow {
                    id,
                    value,
                    source: "auto",
                });
            }
        }
        return Ok(rows);
    }
    let mut accepted = Vec::new();
    for row in js::list(&parsed[field]) {
        let value = text_value(row, 80)?;
        if !value.is_empty()
            && !(field == "nicknames" && weak_nickname(&String::from_utf16_lossy(&value)))
            && !slug(&value).is_empty()
        {
            accepted.push(value);
        }
    }
    let mut taken = HashSet::new();
    Ok(unique_text(accepted, ROW_CAP)
        .into_iter()
        .map(|value| {
            let id = row_id(field, &slug(&value), &taken);
            taken.insert(id.clone());
            IdentityRow {
                id,
                value,
                source: "auto",
            }
        })
        .collect())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountEmail {
    pub id: Vec<u16>,
    pub address: String,
    pub source: &'static str,
    pub account_id: String,
    pub kind: &'static str,
}

fn email_kind(kind: &Value) -> (&'static str, u8) {
    match kind.as_str() {
        Some("primary") => ("primary", 3),
        Some("sendAs") => ("sendAs", 2),
        _ => ("alias", 1),
    }
}

fn email_id(address: &str) -> Vec<u16> {
    js::units(&format!("identity:emails:{address}"), ID_CAP)
}

fn address(value: &Value) -> Result<String, Error> {
    let source = js::text(value)?;
    let text = js::trim(&source);
    if text.contains(['\r', '\n', '\0']) {
        return Ok(String::new());
    }
    let text = js::trim(
        ANGLED
            .captures(text)
            .and_then(|capture| capture.get(1))
            .map_or(text, |part| part.as_str()),
    );
    let valid = !text
        .chars()
        .any(|ch| js::whitespace(ch) || matches!(ch, '<' | '>' | ',' | ';' | ':' | '"' | '\\'))
        && text.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && !domain.contains('@')
                && domain
                    .char_indices()
                    .any(|(index, ch)| ch == '.' && index > 0 && index + 1 < domain.len())
        });
    Ok(if valid {
        text.to_lowercase()
    } else {
        String::new()
    })
}

fn account_emails(prior: &Value, current: &Value) -> Result<Vec<AccountEmail>, Error> {
    let mut emails = Vec::new();
    if current.is_null() {
        for row in js::list(prior)
            .iter()
            .filter(|row| js::truthy(&row["address"]))
        {
            let address = js::text(&row["address"])?;
            let id = if js::truthy(&row["id"]) {
                js::units(&js::text(&row["id"])?, ID_CAP)
            } else {
                email_id(&address)
            };
            emails.push(AccountEmail {
                id,
                address,
                source: "account",
                account_id: js::text(&row["accountId"])?,
                kind: email_kind(&row["kind"]).0,
            });
        }
        return Ok(emails);
    }
    let mut best = HashMap::new();
    let mut addresses = Vec::new();
    for row in js::list(current) {
        let address = address(&row["address"])?;
        let (_, rank) = email_kind(&row["kind"]);
        if !address.is_empty() && best.get(&address).is_none_or(|(old, _)| rank > *old) {
            best.insert(address.clone(), (rank, js::text(&row["accountId"])?));
        }
        addresses.push(address);
    }
    for (row, address) in js::list(current).iter().zip(addresses) {
        let Some((winning_rank, account_id)) = best.get(&address) else {
            continue;
        };
        let (kind, rank) = email_kind(&row["kind"]);
        if rank == *winning_rank && js::text(&row["accountId"])? == *account_id {
            let (_, account_id) = best.remove(&address).expect("selected address");
            emails.push(AccountEmail {
                id: email_id(&address),
                address,
                source: "account",
                account_id,
                kind,
            });
        }
    }
    Ok(emails)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub owner_name: Vec<u16>,
    pub display_names: Vec<IdentityRow>,
    pub nicknames: Vec<IdentityRow>,
    pub orgs: Vec<IdentityRow>,
    pub emails: Vec<AccountEmail>,
}

/// The model cannot set mailbox addresses. Pass captured account rows separately.
pub fn merge_identity(
    prior: &Value,
    parsed: &Value,
    trusted_emails: &Value,
) -> Result<Identity, Error> {
    let prior_identity = if prior["identity"].is_object() {
        &prior["identity"]
    } else {
        &Value::Null
    };
    let identity = &parsed["identity"];
    let complete = identity.is_object()
        && identity["ownerName"].is_string()
        && FIELDS.iter().all(|name| identity[name].is_array());
    let owner_name = [
        if complete {
            &identity["ownerName"]
        } else {
            &Value::Null
        },
        &parsed["ownerName"],
        &prior["ownerName"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .map(js::trim)
    .find(|name| !name.is_empty())
    .unwrap_or("You");
    Ok(Identity {
        owner_name: js::units(owner_name, 80),
        display_names: identity_rows(prior_identity, identity, "displayNames", complete)?,
        nicknames: identity_rows(prior_identity, identity, "nicknames", complete)?,
        orgs: identity_rows(prior_identity, identity, "orgs", complete)?,
        emails: account_emails(&prior_identity["emails"], trusted_emails)?,
    })
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Rewrite {
    Unchanged {
        error: &'static str,
    },
    Replace {
        field: &'static str,
        index: usize,
        row: IdentityRow,
    },
}

/// A successful rewrite replaces just this row in the supplied identity.
pub fn rewrite_identity_item(
    identity: &Value,
    item_id: &Value,
    value: &Value,
) -> Result<Rewrite, Error> {
    let id = js::text(item_id)?;
    if id.starts_with("identity:emails:") {
        return Ok(Rewrite::Unchanged {
            error: "Account addresses stay with the connected mailbox.",
        });
    }
    let Some(field) = FIELDS
        .into_iter()
        .find(|field| id.starts_with(&format!("identity:{field}:")))
        .filter(|_| identity.is_object() && item_id.is_string())
    else {
        return Ok(Rewrite::Unchanged { error: "" });
    };
    let rows = js::list(&identity[field]);
    let Some(index) = rows.iter().position(|row| row["id"] == *item_id) else {
        return Ok(Rewrite::Unchanged { error: "" });
    };
    let value = text_value(value, 80)?;
    let slug = slug(&value);
    if slug.is_empty() {
        return Ok(Rewrite::Unchanged {
            error: "The model returned an empty rewrite.",
        });
    }
    if field == "nicknames" && weak_nickname(&String::from_utf16_lossy(&value)) {
        return Ok(Rewrite::Unchanged {
            error: "That nickname is too short or too generic to keep.",
        });
    }
    let taken = rows
        .iter()
        .filter(|row| row["id"] != *item_id)
        .filter_map(|row| row["id"].as_str())
        .map(|id| js::units(id, usize::MAX))
        .collect();
    Ok(Rewrite::Replace {
        field,
        index,
        row: IdentityRow {
            id: row_id(field, &slug, &taken),
            value,
            source: "auto",
        },
    })
}
