use jiff::{civil::DateTime, Timestamp};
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
        const MINUTE_NS: i128 = 60_000_000_000;
        let mut cursor_sec = i64::try_from(
            (from.as_nanosecond().div_euclid(MINUTE_NS) + 1).checked_mul(60)?,
        )
        .ok()?;
        let end_sec = cursor_sec.saturating_add(366 * 24 * 60 * 60);
        while cursor_sec <= end_sec {
            let cursor = Timestamp::from_second(cursor_sec).ok()?;
            if self.matches(zone.to_datetime(cursor)) {
                return Some(cursor);
            }
            cursor_sec = cursor_sec.checked_add(60)?;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r4_w1_bug6_cron_dst_fallback_fold_is_monotonic_and_covers_both_01xx_hours() {
        let zone = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let every_minute = parse("* * * * *").unwrap();
        let mut cursor: Timestamp = "2026-11-01T04:59:00Z".parse().unwrap(); // 00:59 EDT
        let end: Timestamp = "2026-11-01T07:00:00Z".parse().unwrap(); // 02:00 EST

        let mut seen = Vec::new();
        while cursor < end {
            let next = every_minute.next(cursor, &zone).unwrap();
            assert!(
                next > cursor,
                "cron::next must advance strictly forward: next={next}, from={cursor}"
            );
            seen.push(next);
            cursor = next;
        }
        // 01:00..01:59 EDT (60) + 01:00..01:59 EST (60) + 02:00 EST (1) = 121
        assert_eq!(seen.len(), 121, "expected 121 ticks across DST fall-back fold");
        assert_eq!(seen[0], "2026-11-01T05:00:00Z".parse::<Timestamp>().unwrap());
        assert_eq!(seen[60], "2026-11-01T06:00:00Z".parse::<Timestamp>().unwrap());
        assert_eq!(seen[120], end);

        let at_0130 = parse("30 1 * * *").unwrap();
        // During first 01:xx (01:35 EDT = 05:35Z), next must hit second 01:30 EST (06:30Z).
        let from_first_pass: Timestamp = "2026-11-01T05:35:00Z".parse().unwrap();
        assert_eq!(
            at_0130.next(from_first_pass, &zone),
            Some("2026-11-01T06:30:00Z".parse().unwrap())
        );

        // During second 01:xx before 01:30 (01:15:30 EST = 06:15:30Z), next must NOT jump backward to 05:30Z.
        let from_second_pass: Timestamp = "2026-11-01T06:15:30Z".parse().unwrap();
        let next_second_pass = at_0130.next(from_second_pass, &zone).unwrap();
        assert!(
            next_second_pass > from_second_pass,
            "cron::next went backward: {next_second_pass} <= {from_second_pass}"
        );
        assert_eq!(next_second_pass, "2026-11-01T06:30:00Z".parse::<Timestamp>().unwrap());
    }
}
