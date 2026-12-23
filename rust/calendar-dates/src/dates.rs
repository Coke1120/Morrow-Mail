use chrono::{Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use jiff::tz::TimeZone;

pub const ECMA_MAX_MS: i64 = 8_640_000_000_000_000;
pub const MONTH_MS: i64 = 62 * 24 * 60 * 60 * 1000;
const MS_PER_DAY: i64 = 86_400_000;

/// Howard Hinnant's proleptic Gregorian days since `1970-01-01` (exact for full ECMAScript `±275760` range).
fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    if d > days_in_month(y, m) {
        return None;
    }
    let y = y.checked_sub(i64::from(m <= 2))?;
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m_i64 = i64::from(m);
    let doy = (153 * (m_i64 + if m_i64 > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Format epoch milliseconds to ECMAScript `Date.prototype.toISOString()`,
/// enforcing `|ms| <= 8_640_000_000_000_000`.
pub fn format_iso_ms(ms: i64) -> Option<String> {
    if ms.unsigned_abs() > ECMA_MAX_MS as u64 {
        return None;
    }
    let days = ms.div_euclid(MS_PER_DAY);
    let rem_ms = ms.rem_euclid(MS_PER_DAY);
    let hour = rem_ms / 3_600_000;
    let minute = (rem_ms % 3_600_000) / 60_000;
    let second = (rem_ms % 60_000) / 1000;
    let milli = rem_ms % 1000;
    let (year, month, day) = civil_from_days(days);
    if !(0..=9999).contains(&year) {
        Some(format!(
            "{year:+07}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z"
        ))
    } else {
        Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z"
        ))
    }
}

/// Validate and normalize a `[timeMin, timeMax]` window of at most 62 days.
pub fn month_window(time_min: &str, time_max: &str) -> Option<(String, String)> {
    let start = parse_ecmascript_date(time_min)?;
    let end = parse_ecmascript_date(time_max)?;
    if end <= start || end - start > MONTH_MS {
        return None;
    }
    Some((format_iso_ms(start)?, format_iso_ms(end)?))
}

fn read_tzif_path(path: &std::path::Path, name: &str) -> Option<TimeZone> {
    let bytes = std::fs::read(path).ok()?;
    TimeZone::tzif(name, &bytes).ok()
}

/// Resolve the host local timezone without relying on `jiff/tz-system` or an external tzdb.
pub fn local_timezone() -> TimeZone {
    if let Ok(raw_tz) = std::env::var("TZ") {
        let tz = raw_tz.trim();
        if !tz.is_empty() {
            let clean = tz.strip_prefix(':').unwrap_or(tz);
            if !clean.contains("..") {
                let candidates = if clean.starts_with('/') {
                    vec![std::path::PathBuf::from(clean)]
                } else {
                    vec![
                        std::path::Path::new("/usr/share/zoneinfo").join(clean),
                        std::path::Path::new("/var/db/timezone/zoneinfo").join(clean),
                    ]
                };
                for path in candidates {
                    if let Some(zone) = read_tzif_path(&path, clean) {
                        return zone;
                    }
                }
            }
            if let Ok(zone) = TimeZone::posix(tz) {
                return zone;
            }
        }
    }
    #[cfg(unix)]
    if let Some(zone) = read_tzif_path(std::path::Path::new("/etc/localtime"), "localtime") {
        return zone;
    }
    TimeZone::UTC
}

/// Parse an ISO 8601 / ECMAScript date-time string using the host local timezone for
/// local timestamps without an explicit offset.
pub fn parse_ecmascript_date(input: &str) -> Option<i64> {
    parse_ecmascript_date_in_tz(input, &local_timezone())
}

/// Parse an ISO 8601 / ECMAScript date-time string using an explicit `jiff::tz::TimeZone`
/// for local timestamps (useful for deterministic cross-timezone tests).
pub fn parse_ecmascript_date_in_tz(input: &str, tz: &TimeZone) -> Option<i64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (date_part, rest) = split_date_time(trimmed);
    let (year, month, day, full_ymd) = parse_iso_date(date_part)?;
    let base_days = days_from_civil(i64::from(year), month, day)?;

    let Some(time_and_tz) = rest else {
        // Date-only forms (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, `±YYYYYY-...`) are UTC midnight in ECMAScript.
        let ms = base_days.checked_mul(MS_PER_DAY)?;
        return (ms.unsigned_abs() <= ECMA_MAX_MS as u64).then_some(ms);
    };

    if !full_ymd {
        return None;
    }

    let (time_part, offset_secs) = split_time_and_tz(time_and_tz)?;
    let (hour, minute, second, milli, roll_day) = parse_iso_time(time_part)?;
    let day_index = base_days.checked_add(i64::from(roll_day))?;
    let time_ms = i64::from(hour) * 3_600_000
        + i64::from(minute) * 60_000
        + i64::from(second) * 1000
        + i64::from(milli);
    let wall_utc_ms = day_index.checked_mul(MS_PER_DAY)?.checked_add(time_ms)?;

    if let Some(offset) = offset_secs {
        let fixed = FixedOffset::east_opt(offset)?;
        let utc_ms = wall_utc_ms.checked_sub(i64::from(fixed.local_minus_utc()) * 1000)?;
        return (utc_ms.unsigned_abs() <= ECMA_MAX_MS as u64).then_some(utc_ms);
    }

    let (eff_year, eff_month, eff_day) = civil_from_days(day_index);
    if let (Ok(y32), Some(nd)) = (
        i32::try_from(eff_year),
        NaiveDate::from_ymd_opt(i32::try_from(eff_year).unwrap_or(0), eff_month, eff_day),
    ) {
        let _ = y32;
        let naive_time = NaiveTime::from_hms_milli_opt(hour, minute, second, milli)?;
        let naive_dt = NaiveDateTime::new(nd, naive_time);
        return resolve_local_datetime(naive_dt, tz);
    }

    // Extended years beyond NaiveDate's `±262142` range still resolve via boundary offset.
    let sample_civil = if eff_year >= 0 {
        jiff::civil::date(9999, 12, 30).at(12, 0, 0, 0)
    } else {
        jiff::civil::date(-9999, 1, 2).at(12, 0, 0, 0)
    };
    let offset_secs = tz
        .to_ambiguous_zoned(sample_civil)
        .compatible()
        .map(|z| z.offset().seconds())
        .unwrap_or(0);
    let ms = wall_utc_ms.checked_sub(i64::from(offset_secs) * 1000)?;
    (ms.unsigned_abs() <= ECMA_MAX_MS as u64).then_some(ms)
}

fn split_date_time(s: &str) -> (&str, Option<&str>) {
    let bytes = s.as_bytes();
    let start = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    for (idx, &b) in bytes.iter().enumerate().skip(start) {
        if matches!(b, b'T' | b't' | b' ') {
            return (&s[..idx], Some(&s[idx + 1..]));
        }
    }
    (s, None)
}

fn parse_iso_date(s: &str) -> Option<(i32, u32, u32, bool)> {
    let (sign, body, extended) = if let Some(rest) = s.strip_prefix('+') {
        (1i32, rest, true)
    } else if let Some(rest) = s.strip_prefix('-') {
        (-1i32, rest, true)
    } else {
        (1i32, s, false)
    };

    let mut parts = body.split('-');
    let year_str = parts.next()?;
    let expected_year_len = if extended { 6 } else { 4 };
    if year_str.len() != expected_year_len || !year_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let raw_year: i32 = year_str.parse().ok()?;
    if sign < 0 && raw_year == 0 {
        // ECMAScript rejects `-000000`.
        return None;
    }
    let year = sign * raw_year;

    let Some(month_str) = parts.next() else {
        return Some((year, 1, 1, false));
    };
    if month_str.len() != 2 || !month_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let month: u32 = month_str.parse().ok()?;

    let Some(day_str) = parts.next() else {
        return Some((year, month, 1, false));
    };
    if parts.next().is_some() || day_str.len() != 2 || !day_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let day: u32 = day_str.parse().ok()?;
    Some((year, month, day, true))
}

fn split_time_and_tz(s: &str) -> Option<(&str, Option<i32>)> {
    if s.is_empty() {
        return None;
    }
    if let Some(stem) = s.strip_suffix(['Z', 'z']) {
        return Some((stem, Some(0)));
    }
    // Check for `+HH:MM`, `-HH:MM`, `+HHMM`, `-HHMM`.
    let bytes = s.as_bytes();
    if let Some(pos) = bytes.iter().rposition(|&b| b == b'+' || b == b'-') {
        let sign = if bytes[pos] == b'-' { -1 } else { 1 };
        let tz = &s[pos + 1..];
        let (hh, mm) = if let Some((h, m)) = tz.split_once(':') {
            if h.len() != 2
                || m.len() != 2
                || !h.bytes().all(|b| b.is_ascii_digit())
                || !m.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?)
        } else if tz.len() == 4 && tz.bytes().all(|b| b.is_ascii_digit()) {
            (tz[..2].parse::<i32>().ok()?, tz[2..].parse::<i32>().ok()?)
        } else {
            return None;
        };
        if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) {
            return None;
        }
        return Some((&s[..pos], Some(sign * (hh * 3600 + mm * 60))));
    }
    Some((s, None))
}

fn parse_iso_time(s: &str) -> Option<(u32, u32, u32, u32, bool)> {
    let mut parts = s.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    if h_str.len() != 2
        || m_str.len() != 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u32 = h_str.parse().ok()?;
    let minute: u32 = m_str.parse().ok()?;

    let (second, milli, has_nonzero_frac) = if let Some(sec_part) = parts.next() {
        if parts.next().is_some() {
            return None;
        }
        if let Some((sec_str, frac_str)) = sec_part.split_once('.') {
            if sec_str.len() != 2
                || frac_str.is_empty()
                || !sec_str.bytes().all(|b| b.is_ascii_digit())
                || !frac_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let sec: u32 = sec_str.parse().ok()?;
            let has_nonzero_frac = frac_str.bytes().any(|b| b != b'0');
            let mut ms_buf = [b'0'; 3];
            for (dst, src) in ms_buf.iter_mut().zip(frac_str.bytes()) {
                *dst = src;
            }
            let ms: u32 = std::str::from_utf8(&ms_buf).ok()?.parse().ok()?;
            (sec, ms, has_nonzero_frac)
        } else {
            if sec_part.len() != 2 || !sec_part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (sec_part.parse::<u32>().ok()?, 0, false)
        }
    } else {
        (0, 0, false)
    };

    if hour == 24 && minute == 0 && second == 0 && !has_nonzero_frac {
        return Some((0, 0, 0, 0, true));
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some((hour, minute, second, milli, false))
}

/// Dual-layer local datetime resolution:
/// 1. Try Jiff (`TimeZone::to_ambiguous_timestamp(civil).compatible()`), which matches
///    V8/ECMAScript DST gaps and folds across all IANA zones up to `jiff::Timestamp::MAX`
///    (`9999-12-30T22:00:00.999999999Z`).
/// 2. Whenever `civil` cannot be constructed (extended years `±YYYYYY`) OR `compatible()`
///    returns `Err` (including the `9999-12-30T22:00:01..9999-12-31T23:59:59.999` boundary),
///    seamlessly fall back to Chrono arithmetic using the zone's boundary offset and
///    clamp to `ECMA_MAX_MS`.
fn resolve_local_datetime(naive_dt: NaiveDateTime, tz: &TimeZone) -> Option<i64> {
    if let Ok(civil) = to_jiff_civil(naive_dt) {
        if let Ok(ts) = tz.to_ambiguous_timestamp(civil).compatible() {
            let ms = ts.as_millisecond();
            return (ms.unsigned_abs() <= ECMA_MAX_MS as u64).then_some(ms);
        }
    }

    // Layer 2: Chrono fallback for 9999-12-30T22:00:01..9999-12-31T23:59:59.999 and extended years.
    let sample_civil = if naive_dt.year() >= 0 {
        jiff::civil::date(9999, 12, 30).at(12, 0, 0, 0)
    } else {
        jiff::civil::date(-9999, 1, 2).at(12, 0, 0, 0)
    };
    let offset_secs = tz
        .to_ambiguous_zoned(sample_civil)
        .compatible()
        .map(|z| z.offset().seconds())
        .unwrap_or(0);
    let fixed = FixedOffset::east_opt(offset_secs)?;
    let ms = naive_dt.and_utc().timestamp_millis() - i64::from(fixed.local_minus_utc()) * 1000;
    (ms.unsigned_abs() <= ECMA_MAX_MS as u64).then_some(ms)
}

fn to_jiff_civil(naive_dt: NaiveDateTime) -> Result<jiff::civil::DateTime, jiff::Error> {
    let year = i16::try_from(naive_dt.year())
        .map_err(|_| jiff::Error::from_args(format_args!("year out of jiff range")))?;
    let month = i8::try_from(naive_dt.month()).unwrap_or(0);
    let day = i8::try_from(naive_dt.day()).unwrap_or(0);
    let hour = i8::try_from(naive_dt.hour()).unwrap_or(0);
    let minute = i8::try_from(naive_dt.minute()).unwrap_or(0);
    let second = i8::try_from(naive_dt.second()).unwrap_or(0);
    let subsec_nanos = i32::try_from(naive_dt.and_utc().timestamp_subsec_nanos()).unwrap_or(0);
    jiff::civil::DateTime::new(year, month, day, hour, minute, second, subsec_nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jiff_9999_12_31_boundary_falls_back_to_chrono_seamlessly() {
        let utc = TimeZone::UTC;
        // Just inside Jiff's Timestamp::MAX (9999-12-30T22:00:00Z).
        assert_eq!(
            parse_ecmascript_date_in_tz("9999-12-30T22:00:00", &utc).and_then(format_iso_ms),
            Some("9999-12-30T22:00:00.000Z".to_owned())
        );
        // Past Jiff's Timestamp::MAX: previously dropped to None in #1031!
        for input in [
            "9999-12-30T22:00:01",
            "9999-12-31T01:00:00",
            "9999-12-31T04:00:00",
            "9999-12-31T23:59:59.999",
        ] {
            let ms = parse_ecmascript_date_in_tz(input, &utc)
                .unwrap_or_else(|| panic!("expected valid ms for {input}"));
            let iso = format_iso_ms(ms).expect("valid ISO");
            assert!(iso.starts_with(input), "expected {input} -> {iso}");
        }
        // System timezone also resolves 9999-12-31 without returning None.
        assert!(parse_ecmascript_date("9999-12-31T02:00:00").is_some());
        assert!(parse_ecmascript_date("9999-12-31T23:59:59.999").is_some());
    }

    #[test]
    fn dst_and_extended_year_bounds_match_ecmascript() {
        // America/New_York POSIX rule: EST5EDT,M3.2.0,M11.1.0
        let ny = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        // Spring forward gap: 2026-03-08 02:30 -> 03:30 EDT (07:30Z).
        assert_eq!(
            parse_ecmascript_date_in_tz("2026-03-08T02:30:00", &ny).and_then(format_iso_ms),
            Some("2026-03-08T07:30:00.000Z".to_owned())
        );
        // Fall back fold: 2026-11-01 01:30 -> earlier EDT (05:30Z).
        assert_eq!(
            parse_ecmascript_date_in_tz("2026-11-01T01:30:00", &ny).and_then(format_iso_ms),
            Some("2026-11-01T05:30:00.000Z".to_owned())
        );

        // Australia/Lord_Howe 30-minute DST POSIX rule: <+1030>-10:30<+11>-11,M10.1.0,M4.1.0
        let lord_howe = TimeZone::posix("<+1030>-10:30<+11>-11,M10.1.0,M4.1.0").unwrap();
        // 30-min DST gap on 2026-10-04 02:15 -> 02:45 +11:00 (2026-10-03T15:45Z).
        assert_eq!(
            parse_ecmascript_date_in_tz("2026-10-04T02:15:00", &lord_howe).and_then(format_iso_ms),
            Some("2026-10-03T15:45:00.000Z".to_owned())
        );

        // Positive +14:00 (Pacific/Apia) boundary check on 9999-12-31.
        let plus14 = TimeZone::fixed(jiff::tz::offset(14));
        assert_eq!(
            parse_ecmascript_date_in_tz("9999-12-31T02:00:00", &plus14).and_then(format_iso_ms),
            Some("9999-12-30T12:00:00.000Z".to_owned())
        );

        // Extended years & ECMAScript max bounds.
        assert_eq!(
            parse_ecmascript_date("+275760-09-13T00:00:00.000Z"),
            Some(ECMA_MAX_MS)
        );
        assert_eq!(
            parse_ecmascript_date("-271821-04-20T00:00:00.000Z"),
            Some(-ECMA_MAX_MS)
        );
        assert_eq!(parse_ecmascript_date("+275760-09-13T00:00:00.001Z"), None);
        assert_eq!(parse_ecmascript_date("-000000-01-01"), None);
        assert_eq!(days_from_civil(i64::MAX, 1, 1), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil((i64::MAX / 400) * 400, 1, 1), None);
        assert_eq!(parse_ecmascript_date("+999999-01-01T00:00:00Z"), None);
        assert_eq!(format_iso_ms(ECMA_MAX_MS + 1), None);
        assert_eq!(
            format_iso_ms(ECMA_MAX_MS),
            Some("+275760-09-13T00:00:00.000Z".to_owned())
        );
        // `local_timezone()` resolves without panicking or calling `TimeZone::system()`.
        let local_tz = local_timezone();
        assert!(parse_ecmascript_date_in_tz("2026-06-01T12:00:00", &local_tz).is_some());
    }

    #[test]
    fn parse_iso_time_rejects_nonzero_submillis_at_hour_24() {
        assert_eq!(parse_iso_time("24:00:00"), Some((0, 0, 0, 0, true)));
        assert_eq!(parse_iso_time("24:00:00.000"), Some((0, 0, 0, 0, true)));
        assert_eq!(parse_iso_time("24:00:00.00000"), Some((0, 0, 0, 0, true)));
        assert_eq!(parse_iso_time("24:00:00.0001"), None);
        assert_eq!(parse_iso_time("24:00:00.1"), None);
        assert_eq!(parse_ecmascript_date("2026-05-01T24:00:00.0001Z"), None);
        assert_eq!(
            parse_ecmascript_date("2026-05-01T24:00:00.000Z").and_then(format_iso_ms),
            Some("2026-05-02T00:00:00.000Z".to_owned())
        );
    }

    #[test]
    fn split_time_and_tz_rejects_non_ascii_and_non_digit_offsets() {
        // 4-byte UTF-8 offset ("1漢" is 1 + 3 = 4 bytes) must not panic on slicing.
        assert_eq!(split_time_and_tz("12:00:00+1漢"), None);
        assert_eq!(parse_ecmascript_date("2026-05-05T12:00:00+1漢"), None);
        // Non-digit characters inside HH:MM or HHMM offsets must be rejected.
        assert_eq!(split_time_and_tz("12:00:00+01:+0"), None);
        assert_eq!(split_time_and_tz("12:00:00+01:-0"), None);
        assert_eq!(split_time_and_tz("12:00:00+01:漢"), None);
        assert_eq!(split_time_and_tz("12:00:00++100"), None);
        // Valid ASCII-digit offsets continue to work.
        assert_eq!(
            split_time_and_tz("12:00:00+08:00"),
            Some(("12:00:00", Some(28_800)))
        );
        assert_eq!(
            split_time_and_tz("12:00:00-0530"),
            Some(("12:00:00", Some(-19_800)))
        );
    }
}
