#[path = "../../desktop-fixture/zip_directory.rs"]
mod zip_directory;

use std::fmt::Write;

use serde::{ser::Error as _, Serialize, Serializer};
use serde_json::{value::RawValue, Value};

use crate::{js, Error, MIB};

const ROWS: usize = 100;
const COLUMNS: usize = 32;
const CELL: usize = 4_096;
pub const ICS_MAX_BYTES: usize = 256 * 1024;
const ICS_MAX_EVENTS: usize = 50;
const ICS_MAX_LINE_BYTES: usize = 16_384;
const ICS_MAX_FIELD_CHARS: usize = 512;
const ICS_MAX_DESCRIPTION_CHARS: usize = 4_096;
const INVALID_TABLE: Error = Error::new(
    "invalid-data-preview",
    "This file is not a supported UTF-8 table.",
);
const INVALID_ICS: Error = Error::new(
    "invalid-data-preview",
    "This file is not a valid calendar invite (.ics).",
);
const ICS_TOO_LARGE: &str = "This calendar file exceeds the 256 KiB preview limit.";
const QUOTE: u16 = b'"' as u16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Csv,
    Tsv,
    Zip,
    Ics,
}

pub fn kind(file: &Value) -> Option<Kind> {
    let mime = if js::truthy(&file["mimeType"]) {
        &file["mimeType"]
    } else {
        &file["contentType"]
    };
    let mime = js::string_or_empty(mime).to_lowercase();
    let mime = js::trim(mime.split(';').next().unwrap_or_default());
    match mime {
        "text/csv" | "application/csv" => return Some(Kind::Csv),
        "text/tab-separated-values" => return Some(Kind::Tsv),
        "application/zip" | "application/x-zip-compressed" => return Some(Kind::Zip),
        "text/calendar" | "application/ics" => return Some(Kind::Ics),
        _ => {}
    }
    if !matches!(mime, "" | "application/octet-stream" | "text/plain") {
        return None;
    }
    let name = if js::truthy(&file["filename"]) {
        &file["filename"]
    } else {
        &file["name"]
    };
    let name = js::string_or_empty(name).to_lowercase();
    if name.ends_with(".csv") {
        Some(Kind::Csv)
    } else if name.ends_with(".tsv") {
        Some(Kind::Tsv)
    } else if mime != "text/plain" && name.ends_with(".zip") {
        Some(Kind::Zip)
    } else if name.ends_with(".ics") {
        Some(Kind::Ics)
    } else {
        None
    }
}

pub fn max_bytes(kind: Option<Kind>) -> usize {
    match kind {
        Some(Kind::Zip) => zip_directory::MAX_BYTES as usize,
        Some(Kind::Ics) => ICS_MAX_BYTES,
        _ => MIB,
    }
}

#[derive(Debug, serde::Serialize)]
#[serde(untagged)]
pub enum Preview {
    Table(Table),
    // Carries structured JSON previews (ZIP listings and ICS calendar previews)
    // so downstream callers matching Preview stay wire- and source-compatible.
    Zip(Value),
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IcsPreview {
    #[serde(rename = "type")]
    pub kind: Kind,
    pub method: String,
    pub calendar_name: String,
    pub events: Vec<IcsEvent>,
    pub total: usize,
    pub shortened: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IcsEvent {
    pub uid: String,
    pub summary: String,
    pub start: Option<IcsDateTime>,
    pub end: Option<IcsDateTime>,
    pub all_day: bool,
    pub location: String,
    pub organizer: String,
    pub organizer_email: String,
    pub status: String,
    pub description: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IcsDateTime {
    pub raw: String,
    pub iso: String,
    pub utc: bool,
    pub date_only: bool,
    pub tzid: String,
}

#[derive(Debug, serde::Serialize)]
pub struct Table {
    #[serde(rename = "type")]
    pub kind: Kind,
    pub rows: Vec<Vec<Cell>>,
    pub total: usize,
    pub columns: usize,
    pub shortened: bool,
}

#[derive(Debug)]
pub struct Cell(Vec<u16>);

impl Serialize for Cell {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Node can clip a surrogate pair in half. Preserve the final high surrogate as a JSON escape.
        if let Some((&last, prefix)) = self.0.split_last() {
            if (0xd800..=0xdbff).contains(&last) {
                let prefix = String::from_utf16(prefix).map_err(S::Error::custom)?;
                let mut json = serde_json::to_string(&prefix).map_err(S::Error::custom)?;
                json.pop();
                write!(json, "\\u{last:04x}\"").map_err(S::Error::custom)?;
                return RawValue::from_string(json)
                    .map_err(S::Error::custom)?
                    .serialize(serializer);
            }
        }
        let text = String::from_utf16(&self.0).map_err(S::Error::custom)?;
        serializer.serialize_str(&text)
    }
}

pub fn parse(raw: &[u8], kind: Kind) -> Result<Preview, Error> {
    if raw.len() > max_bytes(Some(kind)) {
        let message = match kind {
            Kind::Zip => zip_directory::TOO_LARGE,
            Kind::Ics => ICS_TOO_LARGE,
            _ => "This file exceeds the 1 MiB preview limit.",
        };
        return Err(Error::new("too-large", message));
    }
    match kind {
        Kind::Zip => zip_directory::read(raw)
            .map(Preview::Zip)
            .map_err(|message| Error::new("invalid-data-preview", message)),
        Kind::Ics => parse_ics(raw).and_then(|ics| {
            serde_json::to_value(ics)
                .map(Preview::Zip)
                .map_err(|_| INVALID_ICS)
        }),
        _ => table(raw, kind).map(Preview::Table),
    }
}

fn line_end(unit: u16) -> bool {
    unit == u16::from(b'\r') || unit == u16::from(b'\n')
}

fn table(raw: &[u8], kind: Kind) -> Result<Table, Error> {
    let text = std::str::from_utf8(raw).map_err(|_| INVALID_TABLE)?;
    if text.contains('\0') {
        return Err(INVALID_TABLE);
    }
    let units: Vec<_> = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .encode_utf16()
        .collect();
    let delimiter = u16::from(if matches!(kind, Kind::Tsv) {
        b'\t'
    } else {
        b','
    });
    let mut table = Table {
        kind,
        rows: Vec::new(),
        total: 0,
        columns: 0,
        shortened: false,
    };
    let mut cursor = 0;
    while cursor < units.len() {
        let mut row = Vec::new();
        let mut fields = 0;
        loop {
            let keep = table.total < ROWS && fields < COLUMNS;
            let mut cell = Vec::new();
            let mut add = |part: &[u16]| {
                if keep {
                    let room = CELL - cell.len();
                    table.shortened |= part.len() > room;
                    cell.extend_from_slice(&part[..part.len().min(room)]);
                }
            };
            if units.get(cursor) == Some(&QUOTE) {
                let mut start = cursor + 1;
                loop {
                    let quote = start
                        + units[start..]
                            .iter()
                            .position(|&unit| unit == QUOTE)
                            .ok_or(INVALID_TABLE)?;
                    if units.get(quote + 1) == Some(&QUOTE) {
                        add(&units[start..=quote]);
                        start = quote + 2;
                    } else {
                        add(&units[start..quote]);
                        cursor = quote + 1;
                        if units
                            .get(cursor)
                            .is_some_and(|&unit| unit != delimiter && !line_end(unit))
                        {
                            return Err(INVALID_TABLE);
                        }
                        break;
                    }
                }
            } else {
                let start = cursor;
                while let Some(&unit) = units
                    .get(cursor)
                    .filter(|&&unit| unit != delimiter && !line_end(unit))
                {
                    if unit == QUOTE {
                        return Err(INVALID_TABLE);
                    }
                    cursor += 1;
                }
                add(&units[start..cursor]);
            }
            if keep {
                row.push(Cell(cell));
            }
            fields += 1;
            if units.get(cursor) != Some(&delimiter) {
                break;
            }
            cursor += 1;
        }
        if table.total < ROWS {
            table.columns = table.columns.max(row.len());
            table.rows.push(row);
            table.shortened |= fields > COLUMNS;
        }
        table.total += 1;
        if units.get(cursor..cursor + 2) == Some(&[u16::from(b'\r'), u16::from(b'\n')]) {
            cursor += 2;
        } else if cursor < units.len() {
            cursor += 1;
        }
    }
    Ok(table)
}

fn is_bidi_or_format_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn sanitize_single_line(input: &str, max_chars: usize, shortened: &mut bool) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_space = true;
    for ch in input.chars() {
        if is_bidi_or_format_control(ch) {
            continue;
        }
        let mapped = if ch.is_control() {
            if matches!(ch, '\r' | '\n' | '\t') {
                ' '
            } else {
                continue;
            }
        } else {
            ch
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            *shortened = true;
            break;
        }
        out.push(mapped);
        count += 1;
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn sanitize_multiline(input: &str, max_chars: usize, shortened: &mut bool) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if is_bidi_or_format_control(ch) {
            continue;
        }
        let mapped = match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                '\n'
            }
            '\n' => '\n',
            '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if count >= max_chars {
            *shortened = true;
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out.trim().to_owned()
}

fn unescape_ics_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn unfold_ics_lines(raw: &[u8], shortened: &mut bool) -> Result<Vec<String>, Error> {
    let mut byte_lines: Vec<(Vec<u8>, bool)> = Vec::new();
    for raw_line in raw.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if let Some(cont) = line.strip_prefix(b" ").or_else(|| line.strip_prefix(b"\t")) {
            if let Some((last, last_truncated)) = byte_lines.last_mut() {
                let room = ICS_MAX_LINE_BYTES.saturating_sub(last.len());
                if cont.len() <= room {
                    last.extend_from_slice(cont);
                } else {
                    *shortened = true;
                    *last_truncated = true;
                    last.extend_from_slice(&cont[..room]);
                }
                continue;
            }
        }
        if line.len() <= ICS_MAX_LINE_BYTES {
            byte_lines.push((line.to_vec(), false));
        } else {
            *shortened = true;
            byte_lines.push((line[..ICS_MAX_LINE_BYTES].to_vec(), true));
        }
    }

    let mut lines = Vec::with_capacity(byte_lines.len());
    for (idx, (bytes, was_truncated)) in byte_lines.into_iter().enumerate() {
        let valid_str = match std::str::from_utf8(&bytes) {
            Ok(s) => s,
            Err(err) if was_truncated && err.error_len().is_none() => {
                std::str::from_utf8(&bytes[..err.valid_up_to()]).map_err(|_| INVALID_ICS)?
            }
            Err(_) => return Err(INVALID_ICS),
        };
        if valid_str.contains('\0') {
            return Err(INVALID_ICS);
        }
        let s = if idx == 0 {
            valid_str.strip_prefix('\u{feff}').unwrap_or(valid_str)
        } else {
            valid_str
        };
        lines.push(s.to_owned());
    }
    Ok(lines)
}

type IcsParams = Vec<(String, String)>;

fn split_ics_property(line: &str) -> Option<(String, IcsParams, &str)> {
    let mut in_quotes = false;
    let mut colon_idx = None;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => {
                colon_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let colon = colon_idx?;
    let head = &line[..colon];
    let value = &line[colon + 1..];

    let mut segments = Vec::new();
    let mut start = 0usize;
    in_quotes = false;
    for (idx, ch) in head.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                segments.push(&head[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    segments.push(&head[start..]);

    let name = segments.first()?.trim().to_ascii_uppercase();
    if name.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    for seg in segments.iter().skip(1) {
        if let Some((k, v)) = seg.split_once('=') {
            let key = k.trim().to_ascii_uppercase();
            let val = v.trim().trim_matches('"').to_owned();
            if !key.is_empty() {
                params.push((key, val));
            }
        }
    }
    Some((name, params, value))
}

fn find_param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn parse_ics_offset_seconds(tail: &[u8]) -> Option<i64> {
    let sign = match *tail.first()? {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let (hh_bytes, mm_bytes) = match tail.len() {
        5 => (&tail[1..3], &tail[3..5]),
        6 if tail[3] == b':' => (&tail[1..3], &tail[4..6]),
        _ => return None,
    };
    if !hh_bytes.iter().all(u8::is_ascii_digit) || !mm_bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let hh: i64 = std::str::from_utf8(hh_bytes).ok()?.parse().ok()?;
    let mm: i64 = std::str::from_utf8(mm_bytes).ok()?.parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

fn parse_ics_datetime(
    raw_value: &str,
    params: &[(String, String)],
    shortened: &mut bool,
) -> Option<IcsDateTime> {
    let raw = sanitize_single_line(raw_value, ICS_MAX_FIELD_CHARS, shortened);
    if raw.is_empty() {
        return None;
    }
    let value_param = find_param(params, "VALUE").unwrap_or_default();
    let tzid_raw = find_param(params, "TZID").unwrap_or_default();
    let tzid = sanitize_single_line(tzid_raw, ICS_MAX_FIELD_CHARS, shortened);

    let bytes = raw.as_bytes();
    let is_digits = |s: &[u8]| s.iter().all(u8::is_ascii_digit);

    if value_param.eq_ignore_ascii_case("DATE") || bytes.len() == 8 {
        if bytes.len() != 8 || !is_digits(bytes) {
            return None;
        }
        let year: i64 = raw[0..4].parse().ok()?;
        let month: u32 = raw[4..6].parse().ok()?;
        let day: u32 = raw[6..8].parse().ok()?;
        let max_day = crate::eml_preview::days_in_month(year, month)?;
        if year < 1 || day == 0 || day > max_day {
            return None;
        }
        return Some(IcsDateTime {
            iso: format!("{year:04}-{month:02}-{day:02}"),
            raw,
            utc: false,
            date_only: true,
            tzid: String::new(),
        });
    }

    if bytes.len() >= 15
        && is_digits(&bytes[0..8])
        && matches!(bytes[8], b'T' | b't')
        && is_digits(&bytes[9..15])
    {
        let year: i64 = raw[0..4].parse().ok()?;
        let month: u32 = raw[4..6].parse().ok()?;
        let day: u32 = raw[6..8].parse().ok()?;
        let hour: u32 = raw[9..11].parse().ok()?;
        let minute: u32 = raw[11..13].parse().ok()?;
        let second: u32 = raw[13..15].parse().ok()?;
        let max_day = crate::eml_preview::days_in_month(year, month)?;
        if year < 1 || day == 0 || day > max_day || hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        let tail = &bytes[15..];
        if tail.is_empty() {
            return Some(IcsDateTime {
                raw,
                iso: format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"),
                utc: false,
                date_only: false,
                tzid,
            });
        }
        if tail.len() == 1 && matches!(tail[0], b'Z' | b'z') {
            return Some(IcsDateTime {
                raw,
                iso: format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"),
                utc: true,
                date_only: false,
                tzid: "UTC".to_owned(),
            });
        }
        let offset_secs = parse_ics_offset_seconds(tail)?;
        let days = crate::eml_preview::days_from_civil(year, month, day)?;
        let unix_secs = days
            .checked_mul(86_400)?
            .checked_add(
                i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second.min(59)),
            )?
            .checked_sub(offset_secs)?;
        let utc_days = unix_secs.div_euclid(86_400);
        let rem = unix_secs.rem_euclid(86_400);
        let (u_year, u_month, u_day) = crate::eml_preview::civil_from_days(utc_days);
        if !(1..=9999).contains(&u_year) {
            return None;
        }
        let u_hour = rem / 3600;
        let u_min = (rem % 3600) / 60;
        let u_sec = rem % 60;
        return Some(IcsDateTime {
            raw,
            iso: format!(
                "{u_year:04}-{u_month:02}-{u_day:02}T{u_hour:02}:{u_min:02}:{u_sec:02}Z"
            ),
            utc: true,
            date_only: false,
            tzid: "UTC".to_owned(),
        });
    }

    None
}

pub fn parse_ics(raw: &[u8]) -> Result<IcsPreview, Error> {
    if raw.len() > ICS_MAX_BYTES {
        return Err(Error::new("too-large", ICS_TOO_LARGE));
    }
    if raw.contains(&0) {
        return Err(INVALID_ICS);
    }

    let mut shortened = false;
    let lines = unfold_ics_lines(raw, &mut shortened)?;

    let mut saw_vcalendar = false;
    let mut stack: Vec<String> = Vec::new();
    let mut method = String::new();
    let mut calendar_name = String::new();
    let mut events: Vec<IcsEvent> = Vec::new();
    let mut total: usize = 0;
    let mut current_event: Option<IcsEvent> = None;

    for line in &lines {
        if line.trim().is_empty() {
            continue;
        }
        let Some((name, params, value)) = split_ics_property(line) else {
            continue;
        };
        if name == "BEGIN" {
            let comp = value.trim().to_ascii_uppercase();
            if comp == "VCALENDAR" {
                saw_vcalendar = true;
            } else if comp == "VEVENT" && stack.last().map(String::as_str) == Some("VCALENDAR") {
                total += 1;
                if events.len() < ICS_MAX_EVENTS {
                    current_event = Some(IcsEvent {
                        uid: String::new(),
                        summary: String::new(),
                        start: None,
                        end: None,
                        all_day: false,
                        location: String::new(),
                        organizer: String::new(),
                        organizer_email: String::new(),
                        status: String::new(),
                        description: String::new(),
                        url: String::new(),
                    });
                } else {
                    shortened = true;
                    current_event = None;
                }
            }
            stack.push(comp);
            continue;
        }
        if name == "END" {
            let comp = value.trim().to_ascii_uppercase();
            if comp == "VEVENT" && stack.last().map(String::as_str) == Some("VEVENT") {
                if let Some(mut ev) = current_event.take() {
                    if ev.status.is_empty() && method == "CANCEL" {
                        ev.status = "CANCELLED".to_owned();
                    }
                    events.push(ev);
                }
            }
            if let Some(pos) = stack.iter().rposition(|c| c == &comp) {
                stack.truncate(pos);
            }
            continue;
        }

        let current_scope = stack.last().map(String::as_str);
        if current_scope == Some("VCALENDAR") {
            match name.as_str() {
                "METHOD" if method.is_empty() => {
                    method = sanitize_single_line(value, ICS_MAX_FIELD_CHARS, &mut shortened)
                        .to_ascii_uppercase();
                }
                "X-WR-CALNAME" if calendar_name.is_empty() => {
                    let unescaped = unescape_ics_text(value);
                    calendar_name =
                        sanitize_single_line(&unescaped, ICS_MAX_FIELD_CHARS, &mut shortened);
                }
                _ => {}
            }
            continue;
        }

        // Only capture properties directly on VEVENT (ignore nested VALARM fields).
        if current_scope != Some("VEVENT") {
            continue;
        }
        let Some(ev) = current_event.as_mut() else {
            continue;
        };

        match name.as_str() {
            "UID" if ev.uid.is_empty() => {
                ev.uid = sanitize_single_line(value, ICS_MAX_FIELD_CHARS, &mut shortened);
            }
            "SUMMARY" if ev.summary.is_empty() => {
                let unescaped = unescape_ics_text(value);
                ev.summary = sanitize_single_line(&unescaped, ICS_MAX_FIELD_CHARS, &mut shortened);
            }
            "DTSTART" if ev.start.is_none() => {
                if let Some(dt) = parse_ics_datetime(value, &params, &mut shortened) {
                    ev.all_day = dt.date_only;
                    ev.start = Some(dt);
                }
            }
            "DTEND" if ev.end.is_none() => {
                if let Some(dt) = parse_ics_datetime(value, &params, &mut shortened) {
                    ev.end = Some(dt);
                }
            }
            "LOCATION" if ev.location.is_empty() => {
                let unescaped = unescape_ics_text(value);
                ev.location = sanitize_single_line(&unescaped, ICS_MAX_FIELD_CHARS, &mut shortened);
            }
            "ORGANIZER" if ev.organizer.is_empty() && ev.organizer_email.is_empty() => {
                if let Some(cn) = find_param(&params, "CN") {
                    let unescaped = unescape_ics_text(cn);
                    ev.organizer =
                        sanitize_single_line(&unescaped, ICS_MAX_FIELD_CHARS, &mut shortened);
                }
                let trimmed = value.trim();
                let email_raw = if trimmed
                    .get(..7)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:"))
                {
                    &trimmed[7..]
                } else {
                    trimmed
                };
                ev.organizer_email =
                    sanitize_single_line(email_raw, ICS_MAX_FIELD_CHARS, &mut shortened);
            }
            "STATUS" if ev.status.is_empty() => {
                ev.status = sanitize_single_line(value, ICS_MAX_FIELD_CHARS, &mut shortened)
                    .to_ascii_uppercase();
            }
            "DESCRIPTION" if ev.description.is_empty() => {
                let unescaped = unescape_ics_text(value);
                ev.description =
                    sanitize_multiline(&unescaped, ICS_MAX_DESCRIPTION_CHARS, &mut shortened);
            }
            "URL" if ev.url.is_empty() => {
                ev.url = sanitize_single_line(value, ICS_MAX_FIELD_CHARS, &mut shortened);
            }
            _ => {}
        }
    }

    if !saw_vcalendar {
        return Err(INVALID_ICS);
    }

    Ok(IcsPreview {
        kind: Kind::Ics,
        method,
        calendar_name,
        events,
        total,
        shortened,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ics_kind_detection_and_size_limit() {
        assert_eq!(
            kind(&json!({ "mimeType": "text/calendar; charset=utf-8; method=REQUEST" })),
            Some(Kind::Ics)
        );
        assert_eq!(
            kind(&json!({ "mimeType": "application/ics" })),
            Some(Kind::Ics)
        );
        assert_eq!(
            kind(&json!({ "mimeType": "application/octet-stream", "filename": "booking.ICS" })),
            Some(Kind::Ics)
        );
        assert_eq!(
            kind(&json!({ "mimeType": "text/plain", "filename": "invite.ics" })),
            Some(Kind::Ics)
        );
        assert_eq!(max_bytes(Some(Kind::Ics)), ICS_MAX_BYTES);

        let oversized = vec![b'A'; ICS_MAX_BYTES + 1];
        let err = parse(&oversized, Kind::Ics).unwrap_err();
        assert_eq!(err.code, "too-large");
    }

    #[test]
    fn ics_unfolding_timezones_all_day_cancelled_and_valarm() {
        let sample = concat!(
            "\u{feff}BEGIN:VCALENDAR\r\n",
            "VERSION:2.0\r\n",
            "METHOD:REQUEST\r\n",
            "X-WR-CALNAME:Clinic\\, Travel\r\n",
            "BEGIN:VEVENT\r\n",
            "UID:evt-1\r\n",
            "SUMMARY:Dental Checkup\r\n",
            "  with Dr. Chan\r\n",
            "DTSTART;TZID=\"America/New_York\":20260715T090000\r\n",
            "DTEND;TZID=America/New_York:20260715T103000\r\n",
            "LOCATION:Room 4B\\, Central\\; Floor 2\r\n",
            "ORGANIZER;CN=\"Clinic, Desk\":MAILTO:clinic@example.com\r\n",
            "STATUS:CONFIRMED\r\n",
            "DESCRIPTION:Bring ID\\nLine 2\r\n",
            "\tcontinued\\\\end\r\n",
            "URL:https://clinic.example/visit/42\r\n",
            "BEGIN:VALARM\r\n",
            "ACTION:DISPLAY\r\n",
            "SUMMARY:Alarm summary must be ignored\r\n",
            "DESCRIPTION:Alarm description must be ignored\r\n",
            "END:VALARM\r\n",
            "END:VEVENT\r\n",
            "BEGIN:VEVENT\r\n",
            "UID:evt-2\r\n",
            "SUMMARY:Cross-TZ Webinar\r\n",
            "DTSTART:20260510T140000Z\r\n",
            "DTEND:20260510T150000Z\r\n",
            "STATUS:CANCELLED\r\n",
            "END:VEVENT\r\n",
            "BEGIN:VEVENT\r\n",
            "UID:evt-3\r\n",
            "SUMMARY:Company Holiday\r\n",
            "DTSTART;VALUE=DATE:20261225\r\n",
            "DTEND;VALUE=DATE:20261226\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n",
        );

        let parsed = parse_ics(sample.as_bytes()).expect("valid ICS");
        assert_eq!(parsed.kind, Kind::Ics);
        assert_eq!(parsed.method, "REQUEST");
        assert_eq!(parsed.calendar_name, "Clinic, Travel");
        assert_eq!(parsed.total, 3);
        assert!(!parsed.shortened);
        assert_eq!(parsed.events.len(), 3);

        let e0 = &parsed.events[0];
        assert_eq!(e0.summary, "Dental Checkup with Dr. Chan");
        assert_eq!(e0.location, "Room 4B, Central; Floor 2");
        assert_eq!(e0.organizer, "Clinic, Desk");
        assert_eq!(e0.organizer_email, "clinic@example.com");
        assert_eq!(e0.status, "CONFIRMED");
        assert_eq!(e0.description, "Bring ID\nLine 2continued\\end");
        assert_eq!(e0.url, "https://clinic.example/visit/42");
        assert!(!e0.all_day);
        let s0 = e0.start.as_ref().unwrap();
        assert_eq!(s0.iso, "2026-07-15T09:00:00");
        assert_eq!(s0.tzid, "America/New_York");
        assert!(!s0.utc);

        let e1 = &parsed.events[1];
        assert_eq!(e1.status, "CANCELLED");
        let s1 = e1.start.as_ref().unwrap();
        assert_eq!(s1.iso, "2026-05-10T14:00:00Z");
        assert!(s1.utc);
        assert_eq!(s1.tzid, "UTC");

        let e2 = &parsed.events[2];
        assert!(e2.all_day);
        let s2 = e2.start.as_ref().unwrap();
        assert!(s2.date_only);
        assert_eq!(s2.iso, "2026-12-25");
    }

    #[test]
    fn ics_bounds_sanitization_and_invalid_inputs() {
        let mut big = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n");
        for i in 0..55 {
            let extra = if i == 0 {
                format!("SUMMARY:{}bad\u{0007}\u{202e}title\r\n", "x".repeat(600))
            } else {
                format!("SUMMARY:Event {i}\r\n")
            };
            big.push_str("BEGIN:VEVENT\r\n");
            big.push_str(&extra);
            big.push_str("DTSTART:20260501T080000Z\r\n");
            big.push_str("END:VEVENT\r\n");
        }
        big.push_str("END:VCALENDAR\r\n");

        let parsed = parse_ics(big.as_bytes()).expect("bounded ICS");
        assert_eq!(parsed.total, 55);
        assert_eq!(parsed.events.len(), ICS_MAX_EVENTS);
        assert!(parsed.shortened);
        assert_eq!(
            parsed.events[0].summary.chars().count(),
            ICS_MAX_FIELD_CHARS
        );
        assert!(!parsed.events[0].summary.contains('\u{0007}'));
        assert!(!parsed.events[0].summary.contains('\u{202e}'));

        assert_eq!(
            parse_ics(b"not a calendar").unwrap_err().code,
            "invalid-data-preview"
        );
        assert_eq!(
            parse_ics(b"BEGIN:VCALENDAR\0END:VCALENDAR")
                .unwrap_err()
                .code,
            "invalid-data-preview"
        );
    }

    #[test]
    fn ics_parse_serializes_with_type_ics() {
        let raw = b"BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:Flight\r\nDTSTART:20260801T120000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let preview = parse(raw, Kind::Ics).expect("ics preview");
        let json = serde_json::to_value(preview).expect("json value");
        assert_eq!(json["type"], "ics");
        assert_eq!(json["events"][0]["summary"], "Flight");
        assert_eq!(json["events"][0]["start"]["iso"], "2026-08-01T12:00:00Z");
    }

    #[test]
    fn ics_non_ascii_organizer_does_not_panic_on_mailto_check() {
        let raw = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nSUMMARY:Lunch\r\nDTSTART:20260801T120000Z\r\nORGANIZER:張三李四@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let parsed = parse_ics(raw.as_bytes()).expect("non-ASCII organizer should parse safely");
        assert_eq!(parsed.events.len(), 1);
        assert_eq!(parsed.events[0].organizer_email, "張三李四@example.com");
    }

    #[test]
    fn w13_ics_byte_unfolding_rejoins_split_utf8_and_rejects_invalid_bytes() {
        // RFC 5545 §3.1 75-octet fold splitting 3-byte CJK '會' (E6 9C 83) and 4-byte emoji '🎉' (F0 9F 8E 89)
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\xef\xbb\xbfBEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n");
        raw.extend_from_slice(b"SUMMARY:Team \xe6\r\n \x9c\x83\xe8\xad\xb0 \xf0\x9f\n\t\x8e\x89\r\n");
        raw.extend_from_slice(b"DTSTART:20260715T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");

        let parsed = parse_ics(&raw).expect("RFC 5545 mid-UTF-8 folded line must parse");
        assert_eq!(parsed.events.len(), 1);
        assert_eq!(parsed.events[0].summary, "Team 會議 🎉");

        // Long valid UTF-8 line truncated at ICS_MAX_LINE_BYTES on a multi-byte char boundary
        let mut long_raw = b"BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:".to_vec();
        // Fill with 3-byte CJK chars exceeding ICS_MAX_LINE_BYTES (16384)
        let unit = "會".as_bytes();
        while long_raw.len() < ICS_MAX_LINE_BYTES + 128 {
            long_raw.extend_from_slice(unit);
        }
        long_raw.extend_from_slice(b"\r\nDTSTART:20260715T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
        let parsed_long = parse_ics(&long_raw).expect("overlong valid UTF-8 line must truncate safely");
        assert!(parsed_long.shortened);
        assert_eq!(parsed_long.events.len(), 1);

        // Invalid UTF-8 bytes after unfolding must remain fail-closed
        let invalid_utf8 = b"BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:bad\xff\xfe\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(parse_ics(invalid_utf8).unwrap_err().code, "invalid-data-preview");

        // NUL byte after unfolding must remain fail-closed
        let with_nul = b"BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:a\r\n \x00b\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(parse_ics(with_nul).unwrap_err().code, "invalid-data-preview");
    }

    #[test]
    fn w13_ics_datetime_calendar_bounds_and_offset_normalization() {
        let mut shortened = false;

        // Impossible civil dates must be rejected (no silent Date.UTC rollover)
        for bad in [
            "20260231",
            "20260229",
            "19000229",
            "20260431",
            "00000101",
            "20260231T090000Z",
            "20260229T120000",
            "00000501T080000Z",
        ] {
            assert_eq!(
                parse_ics_datetime(bad, &[], &mut shortened),
                None,
                "expected invalid calendar date to be rejected: {bad}"
            );
        }
        // Valid leap-year dates must succeed
        let leap_date = parse_ics_datetime("20240229", &[("VALUE".into(), "DATE".into())], &mut shortened)
            .expect("2024-02-29 is valid");
        assert_eq!(leap_date.iso, "2024-02-29");
        assert!(leap_date.date_only);
        let leap_2000 = parse_ics_datetime("20000229T120000Z", &[], &mut shortened)
            .expect("2000-02-29 is valid");
        assert_eq!(leap_2000.iso, "2000-02-29T12:00:00Z");

        // Trailing garbage on DATE and DATE-TIME must be rejected
        assert_eq!(
            parse_ics_datetime("20261225junk", &[("VALUE".into(), "DATE".into())], &mut shortened),
            None
        );
        assert_eq!(
            parse_ics_datetime("20261225T090000", &[("VALUE".into(), "DATE".into())], &mut shortened),
            None
        );
        for bad_dt in [
            "20260510T140000Zjunk",
            "20260715T090000+08",
            "20260715T090000+2400",
            "20260715T090000+0860",
            "20260715T090000+08:00Z",
            "20260715T090000garbage",
            "00010101T000000+0800",
            "99991231T230000-0800",
        ] {
            assert_eq!(
                parse_ics_datetime(bad_dt, &[], &mut shortened),
                None,
                "expected malformed datetime suffix to be rejected: {bad_dt}"
            );
        }

        // Valid ±HHMM and ±HH:MM offsets normalize to UTC Z
        let plus8 = parse_ics_datetime("20260715T090000+0800", &[], &mut shortened)
            .expect("+0800 offset should normalize to UTC");
        assert_eq!(plus8.iso, "2026-07-15T01:00:00Z");
        assert!(plus8.utc);
        assert_eq!(plus8.tzid, "UTC");

        let cross_day_back = parse_ics_datetime("20260715T020000+08:00", &[], &mut shortened)
            .expect("+08:00 crossing midnight backward");
        assert_eq!(cross_day_back.iso, "2026-07-14T18:00:00Z");
        assert!(cross_day_back.utc);
        assert_eq!(cross_day_back.tzid, "UTC");

        let cross_day_fwd = parse_ics_datetime("20240228T220000-0500", &[], &mut shortened)
            .expect("-0500 crossing into leap day");
        assert_eq!(cross_day_fwd.iso, "2024-02-29T03:00:00Z");
        assert!(cross_day_fwd.utc);
        assert_eq!(cross_day_fwd.tzid, "UTC");
    }
}
