use jiff::{civil::DateTime, Span, Timestamp};
use serde::Serialize;

use crate::js_space;

pub use jiff::tz::TimeZone;

#[derive(Debug, Serialize)]
pub struct Cron<'a> {
    pub minute: &'a str,
    pub hour: &'a str,
    pub dom: &'a str,
    pub month: &'a str,
    pub dow: &'a str,
    #[serde(skip)]
    masks: [u64; 5],
}

fn digits(text: &str) -> Option<u8> {
    if text.is_empty() || !text.bytes().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    // Field values above 59 fail validation; oversized strides match only their first value.
    Some(
        text.bytes()
            .fold(0u8, |n, ch| n.saturating_mul(10).saturating_add(ch - b'0')),
    )
}

fn field(text: &str, min: u8, max: u8) -> Option<u64> {
    if text == "*" {
        return Some(((1u64 << (max + 1)) - 1) ^ ((1u64 << min) - 1));
    }
    let mut mask = 0;
    for token in text.split(',') {
        let (range, stride) = match token.split_once('/') {
            Some((range, step)) => (range, digits(step)?),
            None => (token, 1),
        };
        let (start, end) = if range == "*" && token.contains('/') {
            (min, max)
        } else if let Some((start, end)) = range.split_once('-') {
            (digits(start)?, digits(end)?)
        } else if !token.contains('/') {
            let value = digits(range)?;
            (value, value)
        } else {
            return None;
        };
        if stride == 0 || start < min || start > end || end > max {
            return None;
        }
        for value in (start..=end).step_by(usize::from(stride)) {
            mask |= 1u64 << value;
        }
    }
    Some(mask)
}

pub fn parse(expr: &str) -> Option<Cron<'_>> {
    let mut tokens = expr.split(js_space).filter(|part| !part.is_empty());
    let (minute, hour, dom, month, dow) = (
        tokens.next()?,
        tokens.next()?,
        tokens.next()?,
        tokens.next()?,
        tokens.next()?,
    );
    if tokens.next().is_some() {
        return None;
    }
    Some(Cron {
        minute,
        hour,
        dom,
        month,
        dow,
        masks: [
            field(minute, 0, 59)?,
            field(hour, 0, 23)?,
            field(dom, 1, 31)?,
            field(month, 1, 12)?,
            field(dow, 0, 7)?,
        ],
    })
}

impl Cron<'_> {
    pub fn matches(&self, local: DateTime) -> bool {
        let [minute, hour, dom, month, dow] = self.masks;
        let has = |mask: u64, value: i8| mask & (1u64 << value) != 0;
        if !has(minute, local.minute()) || !has(hour, local.hour()) || !has(month, local.month()) {
            return false;
        }
        let day = local.weekday().to_sunday_zero_offset();
        let dom_ok = has(dom, local.day());
        let dow_ok = has(dow, day) || day == 0 && has(dow, 7);
        if !self.dom.starts_with('*') && !self.dow.starts_with('*') {
            dom_ok || dow_ok
        } else {
            dom_ok && dow_ok
        }
    }

    pub fn next(&self, from: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        let add_minute = |local: DateTime| {
            let next = local.checked_add(Span::new().minutes(1)).ok()?;
            zone.to_timestamp(next).ok()
        };
        // Date setters use compatible local-time disambiguation, including DST gaps and folds.
        let rounded = zone
            .to_datetime(from)
            .with()
            .second(0)
            .subsec_nanosecond(0)
            .build()
            .ok()?;
        let rounded = zone.to_timestamp(rounded).ok()?;
        let mut cursor = add_minute(zone.to_datetime(rounded))?;
        let end = cursor.as_millisecond() + 366 * 24 * 60 * 60 * 1000;
        while cursor.as_millisecond() <= end {
            let local = zone.to_datetime(cursor);
            if self.matches(local) {
                return Some(cursor);
            }
            cursor = add_minute(local)?;
        }
        None
    }
}
