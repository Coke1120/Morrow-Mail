use crate::{address, addresses, headers, or, rows, string, trim, truthy};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::HashSet;

const INVALID_NAME: &str =
    "Use a sender name of at most 200 characters, without line breaks or control characters.";

pub fn display_name(name: &str) -> Result<&str, &'static str> {
    if name.encode_utf16().count() > 200
        || name
            .chars()
            .any(|ch| matches!(ch, '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}'))
    {
        return Err(INVALID_NAME);
    }
    Ok(trim(name))
}

pub fn domain(input: &str) -> String {
    let value = trim(input).to_lowercase();
    let value = value.strip_prefix('@').unwrap_or(&value);
    if value.len() <= 253
        && value.contains('.')
        && value.split('.').all(|part| {
            let bytes = part.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 63
                && bytes[0].is_ascii_alphanumeric()
                && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|ch| ch.is_ascii_alphanumeric() || *ch == b'-')
        })
    {
        value.to_owned()
    } else {
        String::new()
    }
}

fn entries(value: &Value) -> impl Iterator<Item = (Cow<'_, str>, &Value)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, value)| (Cow::Borrowed(key.as_str()), value))
        .chain(
            value
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(index, value)| (Cow::Owned(index.to_string()), value)),
        )
}

fn address_map(input: &Value, label: &str) -> Result<Map<String, Value>, String> {
    if entries(input).take(101).count() > 100 {
        return Err(format!("Use at most 100 {label} domains."));
    }
    let mut result = Map::new();
    for (key, value) in entries(input) {
        let key = domain(&key);
        let values = value
            .as_array()
            .filter(|rows| !key.is_empty() && rows.len() <= 100)
            .ok_or_else(|| format!("Each {label} domain needs a list of at most 100 addresses."))?;
        let emails: Vec<_> = values.iter().map(|value| address(string(value))).collect();
        if emails.iter().any(String::is_empty) {
            return Err(format!("Enter valid {label} email addresses."));
        }
        if result.insert(key, json!(unique(emails))).is_some() {
            return Err(format!("Each {label} domain can appear only once."));
        }
    }
    Ok(result)
}

fn unique(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

pub fn normalize_settings(input: &Value) -> Result<Value, String> {
    if !input.is_object() {
        return Err("Expected compose settings.".into());
    }
    let cc = address_map(&input["ccByDomain"], "CC")?;
    let bcc = address_map(&input["bccByDomain"], "BCC")?;
    if entries(&input["accounts"]).take(101).count() > 100 {
        return Err("Too many mailbox mappings.".into());
    }
    let mut accounts = Map::new();
    for (id, value) in entries(&input["accounts"]) {
        if id.is_empty()
            || id.encode_utf16().count() > 200
            || matches!(id.as_ref(), "__proto__" | "constructor" | "prototype")
            || !(value.is_object() || value.is_array())
        {
            return Err("Invalid mailbox mapping.".into());
        }
        let mut aliases = Vec::new();
        let mut seen = HashSet::new();
        if truthy(&value["aliases"]) {
            let rows = value["aliases"]
                .as_array()
                .filter(|rows| rows.len() <= 100)
                .ok_or("Use at most 100 aliases per mailbox.")?;
            for row in rows {
                let email = address(string(&row["address"]));
                let key = domain(string(&row["domain"]));
                if email.is_empty()
                    || truthy(&row["domain"]) && key.is_empty()
                    || !seen.insert(email.clone())
                {
                    return Err(
                        "Each alias needs a unique email and an optional valid CC domain.".into(),
                    );
                }
                aliases.push(json!({ "address": email, "domain": key }));
            }
        }
        let preferred = address(string(&value["preferredFromAddress"]));
        let default_domain = domain(string(&value["defaultDomain"]));
        if truthy(&value["preferredFromAddress"]) && preferred.is_empty()
            || truthy(&value["defaultDomain"]) && default_domain.is_empty()
        {
            return Err("Enter a valid preferred From address and default CC domain.".into());
        }
        let skip_reply_signatures = match value.get("skipReplySignatures") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            _ => {
                return Err(
                    "Expected true or false for skipping automatic reply signatures.".into(),
                );
            }
        };
        let mut mapping = json!({
            "aliases": aliases,
            "preferredFromAddress": preferred,
            "defaultDomain": default_domain,
            "skipReplySignatures": skip_reply_signatures,
        });
        let names = &value["senderNames"];
        if !names.is_null() {
            let names = names
                .as_object()
                .ok_or("Expected sender names by exact email address.")?;
            if names.len() > 200 {
                return Err("Use at most 200 sender names per mailbox.".into());
            }
            let mut normalized = Map::new();
            for (key, name) in names {
                let email = headers::bare_address(key);
                if email.is_empty() || normalized.contains_key(&email) {
                    return Err("Each sender name needs a unique exact email address.".into());
                }
                normalized.insert(
                    email,
                    json!(display_name(name.as_str().ok_or(INVALID_NAME)?)?),
                );
            }
            mapping["senderNames"] = normalized.into();
        }
        accounts.insert(id.into_owned(), mapping);
    }
    Ok(json!({ "ccByDomain": cc, "bccByDomain": bcc, "accounts": accounts }))
}

fn prefs<'a>(settings: &'a Value, account: &Value) -> &'a Value {
    &settings["accounts"][string(&account["id"])]
}

/// Resolve the captured account and aliases using normalized compose settings.
pub fn identities(account: &Value, settings: &Value) -> Vec<Value> {
    let primary = address(string(&account["email"]));
    let mut result = Vec::new();
    if !primary.is_empty() {
        result.push(json!({ "email": primary, "source": "account", "verified": true }));
    }
    for item in account["sendAs"].as_array().into_iter().flatten() {
        let email = address(string(or(&item["email"], &item["sendAsEmail"])));
        if email.is_empty() || item["verificationStatus"] == "pending" || item["verified"] == false
        {
            continue;
        }
        let mut row = item.clone();
        row["email"] = json!(email);
        row["source"] = json!(or(&item["source"], &json!("provider")));
        if let Some(old) = result.iter_mut().find(|old| old["email"] == email) {
            *old = row;
        } else {
            result.push(row);
        }
    }
    let prefs = prefs(settings, account);
    for email in prefs["aliases"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| &row["address"])
        .chain(std::iter::once(&prefs["preferredFromAddress"]))
        .filter(|email| truthy(email))
    {
        if !result.iter().any(|row| row["email"] == *email) {
            result.push(json!({ "email": email, "source": "configured", "verified": false }));
        }
    }

    let provider_name = |value: &Value| display_name(string(value)).unwrap_or("").to_owned();
    let primary_row = result.iter().find(|row| row["email"] == primary);
    let primary_name = if let Some(row) = primary_row.filter(|row| row["source"] == "gmail") {
        provider_name(&row["name"])
    } else {
        provider_name(or(
            &account["senderName"],
            or(&account["display_name"], &account["name"]),
        ))
    };
    for row in &mut result {
        let gmail = row["source"] == "gmail";
        let is_primary = row["email"] == primary;
        let own_name = provider_name(&row["name"]);
        let name = if own_name.is_empty() && (gmail || is_primary) {
            &primary_name
        } else {
            &own_name
        };
        let override_name = prefs["senderNames"].get(string(&row["email"]));
        let shown = override_name.map_or_else(|| name.clone(), provider_name);
        row["displayName"] = json!(shown);
        row["defaultName"] = json!(name);
        row["isPrimary"] = json!(is_primary);
        row["nameOverridden"] = json!(override_name.is_some());
        row["nameSource"] = json!(if override_name.is_some() {
            "morrow"
        } else if gmail {
            "gmail"
        } else if name.is_empty() {
            "address"
        } else {
            "account"
        });
    }
    result
}

fn preferred(account: &Value, settings: &Value, identities: &[Value]) -> String {
    let requested = address(string(or(
        &prefs(settings, account)["preferredFromAddress"],
        &account["preferredFromAddress"],
    )));
    identities
        .iter()
        .find(|row| row["email"] == requested)
        .or_else(|| identities.iter().find(|row| truthy(&row["isDefault"])))
        .or_else(|| identities.first())
        .map_or("", |row| string(&row["email"]))
        .to_owned()
}

pub fn account_identity(account: &Value, settings: &Value) -> Value {
    let cache: Value = serde_json::from_str(string(&account["send_as_json"])).unwrap_or_default();
    let mut view = json!({ "id": account["id"], "email": account["email"], "senderName": account["display_name"] });
    if cache["email"] == account["email"] && cache["identities"].is_array() {
        view["sendAs"] = cache["identities"].clone();
    }
    let identities = identities(&view, settings);
    json!({ "sendAs": identities, "preferredFromAddress": preferred(&view, settings, &identities) })
}

pub fn defaults(from: &str, account: &Value, settings: &Value, kind: &str) -> Value {
    let from = address(from);
    let prefs = prefs(settings, account);
    let mapped = prefs["aliases"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["address"] == from && truthy(&row["domain"]));
    let policy = mapped.map_or_else(
        || from.split('@').nth(1).unwrap_or(""),
        |row| string(&row["domain"]),
    );
    let cc = if matches!(kind, "" | "new")
        && settings["ccByDomain"].get(policy).is_none()
        && truthy(&prefs["defaultDomain"])
    {
        string(&prefs["defaultDomain"])
    } else {
        policy
    };
    json!({ "policyDomain": policy, "ccDomain": cc,
        "cc": settings["ccByDomain"][cc].as_array().cloned().unwrap_or_default(),
        "bcc": settings["bccByDomain"][policy].as_array().cloned().unwrap_or_default() })
}

pub fn resolve(
    account: &Value,
    message: &Value,
    settings: &Value,
    kind: &str,
    explicit: &str,
) -> Value {
    let identities = identities(account, settings);
    let mine: Vec<_> = identities.iter().map(|row| string(&row["email"])).collect();
    let primary = address(string(&account["email"]));
    let headers = &message["recipientHeaders"];
    let candidates: Vec<_> = ["originalTo", "envelopeTo", "deliveredTo"]
        .iter()
        .map(|key| &headers[*key])
        .filter(|value| value.is_array())
        .chain(["to", "cc", "bcc"].iter().map(|key| &message[*key]))
        .flat_map(addresses)
        .filter(|email| mine.contains(&email.as_str()))
        .collect();
    let received = candidates
        .iter()
        .find(|email| **email != primary)
        .or_else(|| candidates.first());
    let own_from = addresses(or(&message["fromAddress"], &message["from"]))
        .into_iter()
        .find(|email| mine.contains(&email.as_str()));
    let requested = address(explicit);
    let from = if requested.is_empty() {
        received
            .or(own_from.as_ref())
            .cloned()
            .unwrap_or_else(|| preferred(account, settings, &identities))
    } else {
        requested
    };
    let defaults = defaults(&from, account, settings, kind);
    json!({ "fromAddress": from,
        "fromDisplayName": identities.iter().find(|row| row["email"] == from).map_or("", |row| string(&row["displayName"])),
        "receivedAddress": received.map_or("", String::as_str), "domain": defaults["ccDomain"], "policyDomain": defaults["policyDomain"],
        "sendAs": identities, "selfAddresses": mine, "defaultCc": defaults["cc"], "defaultBcc": defaults["bcc"],
        "fallback": truthy(message) && received.is_none() && own_from.is_none() && explicit.is_empty() })
}

pub fn outgoing_identity(
    account: &Value,
    settings: &Value,
    requested: &str,
    name: Option<&Value>,
) -> Result<Value, &'static str> {
    let view = account_identity(account, settings);
    let email = address(if requested.is_empty() {
        string(&view["preferredFromAddress"])
    } else {
        requested
    });
    if email.is_empty() {
        return Err("Choose a valid From email address.");
    }
    let row = rows(&view["sendAs"]).iter().find(|row| row["email"] == email)
        .ok_or("This From address is no longer configured for this mailbox. Add the alias in Email Brain or choose another From address.")?;
    let name = match name {
        Some(name) => display_name(name.as_str().ok_or(INVALID_NAME)?)?,
        None => string(&row["displayName"]),
    };
    Ok(json!({ "fromAddress": email, "fromDisplayName": name }))
}

pub fn mime_from(identity: &Value) -> Value {
    let email = &identity["fromAddress"];
    let name = &identity["fromDisplayName"];
    if truthy(name) {
        json!({ "address": email, "name": name })
    } else {
        email.clone()
    }
}

fn seeded(base: &str, defaults: &Value, exclude: &[&Value], own: &Value) -> String {
    let mut seen: HashSet<_> = exclude
        .iter()
        .copied()
        .chain([own])
        .flat_map(addresses)
        .chain(addresses(&json!(base)))
        .collect();
    let mut text = trim(base).to_owned();
    for email in addresses(defaults) {
        if seen.insert(email.clone()) {
            if !text.is_empty() {
                text.push_str(", ");
            }
            text.push_str(&email);
        }
    }
    text
}

pub fn open_seeds(locked: bool, cc: &str, bcc: &str) -> Value {
    json!({ "cc": { "base": cc, "locked": locked }, "bcc": { "base": bcc, "locked": locked } })
}

pub fn apply_seeds(seeds: &Value, defaults: &Value, fields: &Value, own: &Value) -> Value {
    let cc = if truthy(&seeds["cc"]["locked"]) {
        fields["cc"].clone()
    } else {
        let bcc = if truthy(&seeds["bcc"]["locked"]) {
            &fields["bcc"]
        } else {
            &seeds["bcc"]["base"]
        };
        json!(seeded(
            string(&seeds["cc"]["base"]),
            &defaults["cc"],
            &[&fields["to"], bcc],
            own
        ))
    };
    let bcc = if truthy(&seeds["bcc"]["locked"]) {
        fields["bcc"].clone()
    } else {
        json!(seeded(
            string(&seeds["bcc"]["base"]),
            &defaults["bcc"],
            &[&fields["to"], &cc],
            own
        ))
    };
    json!({ "to": fields["to"], "cc": cc, "bcc": bcc })
}

pub fn saved_name(row: &Value, parsed_from: &[Value]) -> String {
    if let Some(name) = row["from_display_name"].as_str() {
        return display_name(name).unwrap_or("").to_owned();
    }
    let (_, name) = headers::header_parts(string(&row["from_addr"]), parsed_from);
    display_name(&name).unwrap_or("").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_signature_preference_is_optional_and_boolean() {
        let settings = normalize_settings(&json!({
            "accounts": {
                "enabled": { "skipReplySignatures": true },
                "disabled": { "skipReplySignatures": false },
                "legacy": {},
                "null": { "skipReplySignatures": null }
            }
        }))
        .unwrap();
        for (id, expected) in [
            ("enabled", true),
            ("disabled", false),
            ("legacy", false),
            ("null", false),
        ] {
            assert_eq!(settings["accounts"][id]["skipReplySignatures"], expected);
        }
        assert_eq!(normalize_settings(&settings).unwrap(), settings);
        assert_eq!(
            normalize_settings(
                &json!({ "accounts": { "invalid": { "skipReplySignatures": "true" } } })
            )
            .unwrap_err(),
            "Expected true or false for skipping automatic reply signatures."
        );
    }
}
