use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use jiff::tz::TimeZone;
use regex::Regex;
use std::sync::LazyLock;

use crate::js::trim;

pub(crate) static DAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$").unwrap());
static ISO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([+-][0-9]{6}|[0-9]{4})(?:-([0-9]{2})(?:-([0-9]{2}))?)?(?:[Tt ]([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.([0-9]+))?)?([Zz]|[+-][0-9]{2}:?[0-9]{2})?)?$").unwrap()
});

pub fn prefix(value: &str, max: usize) -> &str {
    let mut remaining = max;
    for (offset, ch) in value.char_indices() {
        if ch.len_utf16() > remaining {
            return &value[..offset];
        }
        remaining -= ch.len_utf16();
    }
    value
}

// shortcut: ISO calendar input and RFC 2822 dates, defer nonstandard date
// spellings to the Node adapter if legacy callers start depending on them.
pub(crate) fn parse(value: &str) -> Option<i64> {
    let value = trim(value);
    let Some(parts) = ISO.captures(value) else {
        return DateTime::parse_from_rfc2822(value)
            .ok()
            .map(|date| date.timestamp_millis());
    };
    let number = |index, default| -> Option<u32> {
        parts
            .get(index)
            .map_or(Some(default), |part| part.as_str().parse().ok())
    };
    let year = parts[1].parse().ok()?;
    if &parts[1] == "-000000" {
        return None;
    }
    let day = number(3, 1)?;
    if !(1..=31).contains(&day) || (parts.get(4).is_some() && parts.get(3).is_none()) {
        return None;
    }
    let month_start = NaiveDate::from_ymd_opt(year, number(2, 1)?, 1)?;
    let day = month_start.checked_add_signed(Duration::days(i64::from(day - 1)))?;
    let mut hour = number(4, 0)?;
    let minute = number(5, 0)?;
    let second = number(6, 0)?;
    if second > 59 {
        return None;
    }
    let fraction = parts.get(7).map_or("", |part| part.as_str());
    let millis = fraction
        .bytes()
        .take(3)
        .chain(b"000".iter().copied())
        .take(3)
        .fold(0, |result, digit| result * 10 + u32::from(digit - b'0'));
    let midnight = hour == 24 && minute == 0 && second == 0 && fraction.bytes().all(|d| d == b'0');
    if midnight {
        hour = 0;
    }
    let time = day
        .and_hms_milli_opt(hour, minute, second, millis)?
        .checked_add_signed(Duration::days(i64::from(midnight)))?;
    let zone = parts.get(8).map_or("", |part| part.as_str());
    let millis = match zone {
        "Z" | "z" => time.and_utc().timestamp_millis(),
        "" if parts.get(4).is_none() => time.and_utc().timestamp_millis(),
        "" => local_millis(time)?,
        offset => {
            let digits = offset[1..].replace(':', "");
            let hours: i64 = digits[..2].parse().ok()?;
            let mins: i64 = digits[2..].parse().ok()?;
            if hours > 23 || mins > 59 {
                return None;
            }
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            time.and_utc().timestamp_millis() - sign * (hours * 60 + mins) * 60_000
        }
    };
    Some(millis)
}

fn local_millis(time: NaiveDateTime) -> Option<i64> {
    let Ok(civil) = time.to_string().parse() else {
        // Preserve Chrono's extended-year support outside Jiff's civil range.
        return time
            .and_local_timezone(Local)
            .earliest()
            .map(|date| date.timestamp_millis());
    };
    // JavaScript advances through a gap and picks the earlier instant in a fold.
    TimeZone::system()
        .to_ambiguous_timestamp(civil)
        .compatible()
        .ok()
        .map(|timestamp| timestamp.as_millisecond())
}

pub(crate) fn iso(ms: i64) -> Option<String> {
    let date = DateTime::<Utc>::from_timestamp_millis(ms)?;
    // ECMAScript limits Date to +/- 100 million days.
    if ms.unsigned_abs() > 8_640_000_000_000_000 {
        return None;
    }
    let formatted = date.to_rfc3339_opts(SecondsFormat::Millis, true);
    let year = chrono::Datelike::year(&date);
    if !(0..=9999).contains(&year) {
        let tail = formatted[1..].find('-')? + 1;
        return Some(format!("{year:+07}{}", &formatted[tail..]));
    }
    Some(formatted)
}

pub(crate) fn bounds(start: &str, end: &str, max: i64) -> Option<(String, String)> {
    let start = parse(start)?;
    let end = parse(end)?;
    if end <= start || end - start > max {
        return None;
    }
    Some((iso(start)?, iso(end)?))
}
