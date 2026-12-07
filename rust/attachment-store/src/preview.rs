#[path = "../../desktop-fixture/zip_directory.rs"]
mod zip_directory;

use std::fmt::Write;

use serde::{ser::Error as _, Serialize, Serializer};
use serde_json::{value::RawValue, Value};

use crate::{js, Error, MIB};

const ROWS: usize = 100;
const COLUMNS: usize = 32;
const CELL: usize = 4_096;
const INVALID_TABLE: Error = Error::new(
    "invalid-data-preview",
    "This file is not a supported UTF-8 table.",
);
const QUOTE: u16 = b'"' as u16;

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Csv,
    Tsv,
    Zip,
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
    } else {
        None
    }
}

pub fn max_bytes(kind: Option<Kind>) -> usize {
    if matches!(kind, Some(Kind::Zip)) {
        zip_directory::MAX_BYTES as usize
    } else {
        MIB
    }
}

#[derive(Debug, serde::Serialize)]
#[serde(untagged)]
pub enum Preview {
    Table(Table),
    Zip(Value),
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
            _ => "This file exceeds the 1 MiB preview limit.",
        };
        return Err(Error::new("too-large", message));
    }
    match kind {
        Kind::Zip => zip_directory::read(raw)
            .map(Preview::Zip)
            .map_err(|message| Error::new("invalid-data-preview", message)),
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
