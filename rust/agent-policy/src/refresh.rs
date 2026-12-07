//! Elapsed-time cooldown. The host supplies timestamps parsed from its saved dates.

use crate::Error;
use serde::Serialize;
use serde_json::Value;

const DAY_MS: i64 = 86_400_000;
const MAX_DATE_MS: i64 = 8_640_000_000_000_000;

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Cadence {
    Daily,
    Weekly,
    Manual,
}

pub fn cadence(value: Option<&Value>, loose: bool) -> Result<Cadence, Error> {
    match value.and_then(Value::as_str) {
        Some("daily") => Ok(Cadence::Daily),
        Some("weekly") => Ok(Cadence::Weekly),
        Some("manual") => Ok(Cadence::Manual),
        _ if loose && value.is_none() => Ok(Cadence::Daily),
        _ if loose => Ok(Cadence::Manual),
        _ => Err(Error::new("Brain refresh must be daily, weekly, or manual")),
    }
}

/// Pass the host's date parser to retain its handling of legacy and local dates.
pub fn next_due_at(
    store: Option<&Value>,
    value: Option<&Value>,
    mut parse_date: impl FnMut(&str) -> Option<i64>,
) -> Result<Option<i64>, Error> {
    let interval = match cadence(value, true)? {
        Cadence::Daily => DAY_MS,
        Cadence::Weekly => 7 * DAY_MS,
        Cadence::Manual => return Ok(None),
    };
    let store = store.filter(|store| !store.is_null()).ok_or_else(|| {
        Error::new(format!(
            "Cannot read properties of {} (reading 'generated')",
            if store.is_some() { "null" } else { "undefined" },
        ))
    })?;
    let latest = [&store["generated"]["updatedAt"], &store["refreshAttemptAt"]]
        .into_iter()
        .filter_map(Value::as_str)
        .filter_map(&mut parse_date)
        .filter(|time| (-MAX_DATE_MS..=MAX_DATE_MS).contains(time))
        .max();
    Ok(Some(latest.map_or(0, |time| time + interval)))
}
