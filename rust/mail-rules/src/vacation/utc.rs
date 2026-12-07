use crate::{Error, Result};

const DAY_MS: i64 = 86_400_000;
const UTC_FORMAT: Error = Error::invalid("Use a valid date and time with a UTC timezone.");
const UTC_DATE: Error = Error::invalid("Use a valid date and time.");

fn leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 => {
            if leap(year) {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

pub struct Utc<'a> {
    pub seconds: &'a str,
    pub millis: i64,
    day: (i64, i64, i64),
}

impl<'a> Utc<'a> {
    pub fn parse(raw: &'a str) -> Result<Self> {
        let (date, tail) = raw.split_at_checked(19).ok_or(UTC_FORMAT)?;
        let bytes = date.as_bytes();
        if !bytes.starts_with(b"20")
            || ![(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')]
                .into_iter()
                .all(|(at, sep)| bytes[at] == sep)
        {
            return Err(UTC_FORMAT);
        }
        let digits = |input: &[u8]| -> Result<i64> {
            input.iter().try_fold(0, |n, &c| {
                if c.is_ascii_digit() {
                    Ok(n * 10 + i64::from(c - b'0'))
                } else {
                    Err(UTC_FORMAT)
                }
            })
        };
        let year = digits(&bytes[..4])?;
        let month = digits(&bytes[5..7])?;
        let day = digits(&bytes[8..10])?;
        let hour = digits(&bytes[11..13])?;
        let minute = digits(&bytes[14..16])?;
        let second = digits(&bytes[17..19])?;
        let fraction = if tail == "Z" {
            0
        } else {
            let fraction = tail
                .strip_prefix('.')
                .and_then(|s| s.strip_suffix('Z'))
                .filter(|s| (1..=3).contains(&s.len()))
                .ok_or(UTC_FORMAT)?;
            digits(fraction.as_bytes())? * [0, 100, 10, 1][fraction.len()]
        };

        if !(1..=12).contains(&month)
            || !(1..=days_in_month(year, month)).contains(&day)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return Err(UTC_DATE);
        }

        let days = 10_957 // Days before 2000-01-01 since the Unix epoch.
            + (2000..year).map(|y| 365 + i64::from(leap(y))).sum::<i64>()
            + (1..month).map(|m| days_in_month(year, m)).sum::<i64>()
            + day
            - 1;
        Ok(Self {
            seconds: date,
            millis: days * DAY_MS + ((hour * 60 + minute) * 60 + second) * 1000 + fraction,
            day: (year, month, day),
        })
    }

    pub fn inclusive_day(&self) -> &str {
        &self.seconds[..10]
    }

    pub fn exclusive_day(&self) -> String {
        if self.millis % DAY_MS == 0 {
            return self.inclusive_day().to_owned();
        }
        let (mut year, mut month, mut day) = self.day;
        day += 1;
        if day > days_in_month(year, month) {
            day = 1;
            month += 1;
        }
        if month > 12 {
            month = 1;
            year += 1;
        }
        format!("{year:04}-{month:02}-{day:02}")
    }
}
