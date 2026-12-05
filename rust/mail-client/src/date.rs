use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, SecondsFormat, Utc};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Bounds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub enum DateError {
    InvalidDay,
    Reversed,
}

impl DateError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidDay => "Enter a valid search date.",
            Self::Reversed => "Start date must be on or before end date.",
        }
    }
}

fn calendar_day(text: &str) -> Result<NaiveDate, DateError> {
    let bytes = text.as_bytes();
    if bytes.len() != 10
        || bytes.iter().enumerate().any(|(i, b)| {
            if i == 4 || i == 7 {
                *b != b'-'
            } else {
                !b.is_ascii_digit()
            }
        })
    {
        return Err(DateError::InvalidDay);
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| DateError::InvalidDay)
}

fn iso(time: DateTime<FixedOffset>) -> String {
    let utc = time.to_utc();
    if utc.year() < 0 || utc.year() > 9999 {
        return format!("{:+07}{}", utc.year(), utc.format("-%m-%dT%H:%M:%S%.3fZ"));
    }
    utc.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Resolve local midnight using the host's zone. For a fold use the earlier
/// instant, and for a gap advance by the gap, as JavaScript Date does.
pub fn bounds(
    from: Option<&str>,
    through: Option<&str>,
    resolve: impl Fn(NaiveDate) -> Option<DateTime<FixedOffset>>,
) -> Result<Bounds, DateError> {
    let selected = |text: Option<&str>| {
        text.filter(|s| !s.is_empty())
            .map(|text| {
                let day = calendar_day(text)?;
                let time = resolve(day)
                    .filter(|time| time.date_naive() == day)
                    .ok_or(DateError::InvalidDay)?;
                Ok((day, time))
            })
            .transpose()
    };
    let from = selected(from)?;
    let through = selected(through)?;
    if matches!((from, through), (Some((_, start)), Some((_, end))) if start > end) {
        return Err(DateError::Reversed);
    }
    let before = through
        .map(|(day, _)| {
            day.succ_opt()
                .and_then(&resolve)
                .map(iso)
                .ok_or(DateError::InvalidDay)
        })
        .transpose()?;
    Ok(Bounds {
        from: from.map(|(_, time)| iso(time)),
        before,
    })
}

pub fn utc_midnight(day: NaiveDate) -> Option<DateTime<FixedOffset>> {
    Some(
        day.and_hms_opt(0, 0, 0)?
            .and_local_timezone(Utc)
            .single()?
            .fixed_offset(),
    )
}
