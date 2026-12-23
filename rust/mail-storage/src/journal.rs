use crate::{invalid, Command, Result, Storage, Value, MAX_REPLAY_FRAME_BYTES, MAX_SEQUENCE};
use rusqlite::{
    params_from_iter,
    types::{ToSqlOutput, ValueRef},
    Connection,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fs::File;
use std::io::Read;

pub(crate) const MAGIC: &[u8; 8] = b"MORROWJ1";
pub(crate) const HEADER_SIZE: usize = 80;

#[derive(Serialize, Deserialize)]
pub(crate) struct Record<'a> {
    #[serde(borrow)]
    pub(crate) generation: Cow<'a, str>,
    pub(crate) sequence: u64,
    pub(crate) commands: Vec<WireCommand<'a>>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireCommand<'a> {
    #[serde(borrow)]
    pub(crate) sql: Cow<'a, str>,
    pub(crate) bindings: Vec<Vec<Binding>>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Binding {
    Null,
    Number(serde_json::Number),
    Text(String),
    Blob { bytes: u32 },
}

pub(super) struct Frame<'a> {
    header: [u8; HEADER_SIZE],
    json: Vec<u8>,
    blobs: Vec<&'a [u8]>,
}

impl Frame<'_> {
    pub(super) fn parts(&self) -> impl Iterator<Item = &[u8]> {
        [self.header.as_slice(), self.json.as_slice()]
            .into_iter()
            .chain(self.blobs.iter().copied())
    }
}

pub(crate) fn header_digest(header: &[u8; HEADER_SIZE]) -> [u8; 32] {
    Sha256::new()
        .chain_update(&header[..16])
        .chain_update(&header[48..])
        .finalize()
        .into()
}

fn length(value: usize) -> Result<u32> {
    u32::try_from(value).map_err(|_| invalid("mail journal frame exceeds MORROWJ1 length").into())
}

pub(super) fn sqlite_value(value: &Value) -> ValueRef<'_> {
    match value {
        // better-sqlite3 binds all JavaScript Numbers as doubles.
        Value::Integer(number) => ValueRef::Real(*number as f64),
        other => ValueRef::from(other),
    }
}

pub(super) fn encode<'a>(
    generation: &str,
    sequence: u64,
    commands: &'a [Command],
) -> Result<Frame<'a>> {
    let mut blobs = Vec::new();
    let mut blob_length = 0u32;
    let mut wire = Vec::with_capacity(commands.len());
    for command in commands {
        let mut bindings = Vec::with_capacity(command.bindings.len());
        for params in &command.bindings {
            let mut row = Vec::with_capacity(params.len());
            for value in params {
                if matches!(value, Value::Integer(number) if number.unsigned_abs() > MAX_SEQUENCE) {
                    return Err(invalid(
                        "mail journal integer is outside the JavaScript safe range",
                    )
                    .into());
                }
                row.push(match sqlite_value(value) {
                    ValueRef::Null => Binding::Null,
                    ValueRef::Real(number) => Binding::Number(
                        serde_json::Number::from_f64(number)
                            .ok_or_else(|| invalid("non-finite mail journal number"))?,
                    ),
                    ValueRef::Text(_) => {
                        let Value::Text(text) = value else {
                            unreachable!()
                        };
                        Binding::Text(text.clone())
                    }
                    ValueRef::Blob(blob) => {
                        let bytes = length(blob.len())?;
                        blob_length = blob_length
                            .checked_add(bytes)
                            .ok_or_else(|| invalid("mail journal frame exceeds MORROWJ1 length"))?;
                        blobs.push(blob);
                        Binding::Blob { bytes }
                    }
                    ValueRef::Integer(_) => unreachable!(),
                });
            }
            bindings.push(row);
        }
        wire.push(WireCommand {
            sql: command.sql.as_str().into(),
            bindings,
        });
    }
    let json = serde_json::to_vec(&Record {
        generation: generation.into(),
        sequence,
        commands: wire,
    })?;
    let json_length = length(json.len())?;
    let payload_length = json_length
        .checked_add(blob_length)
        .ok_or_else(|| invalid("mail journal frame exceeds MORROWJ1 length"))?;
    let mut hash = Sha256::new().chain_update(&json);
    for blob in &blobs {
        hash.update(blob);
    }
    let mut header = [0; HEADER_SIZE];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&payload_length.to_be_bytes());
    header[12..16].copy_from_slice(&json_length.to_be_bytes());
    header[48..].copy_from_slice(&hash.finalize());
    let checksum = header_digest(&header);
    header[16..48].copy_from_slice(&checksum);
    Ok(Frame {
        header,
        json,
        blobs,
    })
}

pub(super) fn truncate(file: &File, length: u64) -> std::io::Result<()> {
    file.set_len(length)?;
    file.sync_all()
}

pub(super) fn replay(storage: &mut Storage, file: &mut File, repair_tail: bool) -> Result<()> {
    let size = file.metadata()?.len();
    let mut offset = 0;
    let mut previous = None;
    while size - offset >= HEADER_SIZE as u64 {
        let mut header = [0; HEADER_SIZE];
        file.read_exact(&mut header)?;
        if &header[..8] != MAGIC || header_digest(&header) != header[16..48] {
            return Err(invalid("invalid mail journal header or checksum").into());
        }
        let length = u32::from_be_bytes(header[8..12].try_into()?);
        let json_length = u32::from_be_bytes(header[12..16].try_into()?);
        if json_length == 0 || json_length > length || length > MAX_REPLAY_FRAME_BYTES {
            return Err(invalid("invalid mail journal length").into());
        }
        let Some(end) = offset.checked_add(HEADER_SIZE as u64 + u64::from(length)) else {
            return Err(invalid("mail journal frame length overflow").into());
        };
        if end > size {
            break;
        }

        let mut payload = vec![0u8; length as usize];
        file.read_exact(&mut payload)?;
        if Sha256::digest(&payload)[..] != header[48..] {
            return Err(invalid("mail journal payload checksum mismatch").into());
        }
        let (json, blobs) = payload.split_at(json_length as usize);
        let json = normalize_utf16(json);
        let record: Record<'_> = serde_json::from_slice(&json)?;
        let sequence = record.sequence;
        if record.generation != storage.generation
            || !(1..=MAX_SEQUENCE).contains(&sequence)
            || previous.is_some_and(|last| sequence != last + 1)
        {
            return Err(invalid("mail journal generation or sequence mismatch").into());
        }
        previous = Some(sequence);
        if sequence > storage.sequence {
            if sequence != storage.sequence + 1 {
                return Err(invalid("mail journal has a transaction gap").into());
            }
            storage.apply(sequence, |storage| {
                execute_commands(&storage.db, record.commands, blobs)
            })?;
            storage.sequence = sequence;
        }
        offset = end;
    }
    if offset != size {
        if !repair_tail {
            return Err(invalid("incomplete sealed mail journal").into());
        }
        let remaining = (size - offset) as usize;
        if remaining < HEADER_SIZE {
            let mut tail = vec![0u8; remaining];
            file.read_exact(&mut tail)?;
            let prefix_len = tail.len().min(MAGIC.len());
            if tail[..prefix_len] != MAGIC[..prefix_len] {
                return Err(invalid("invalid mail journal header or checksum").into());
            }
        }
        truncate(file, offset)?;
    }
    Ok(())
}

pub(crate) fn validate_commands(commands: &[WireCommand<'_>], mut blobs: &[u8]) -> Result<()> {
    for command in commands {
        for params in &command.bindings {
            for binding in params {
                match binding {
                    Binding::Null | Binding::Text(_) => {}
                    Binding::Number(number) => {
                        number
                            .as_f64()
                            .ok_or_else(|| invalid("invalid mail journal number"))?;
                    }
                    Binding::Blob { bytes } => {
                        let (_, remaining) = blobs
                            .split_at_checked(*bytes as usize)
                            .ok_or_else(|| invalid("invalid mail journal blob"))?;
                        blobs = remaining;
                    }
                }
            }
        }
    }
    if !blobs.is_empty() {
        return Err(invalid("unexpected mail journal blob data").into());
    }
    Ok(())
}

pub(crate) fn execute_commands(
    db: &Connection,
    commands: Vec<WireCommand<'_>>,
    mut blobs: &[u8],
) -> Result<()> {
    for command in commands {
        let mut stmt = db.prepare(&command.sql)?;
        for params in &command.bindings {
            let values = params
                .iter()
                .map(|binding| match binding {
                    Binding::Null => Ok(ValueRef::Null),
                    Binding::Number(number) => number
                        .as_f64()
                        .map(ValueRef::Real)
                        .ok_or_else(|| invalid("invalid mail journal number")),
                    Binding::Text(text) => Ok(ValueRef::Text(text.as_bytes())),
                    Binding::Blob { bytes } => {
                        let (blob, remaining) = blobs
                            .split_at_checked(*bytes as usize)
                            .ok_or_else(|| invalid("invalid mail journal blob"))?;
                        blobs = remaining;
                        Ok(ValueRef::Blob(blob))
                    }
                })
                .collect::<std::io::Result<Vec<_>>>()?;
            stmt.execute(params_from_iter(
                values.into_iter().map(ToSqlOutput::Borrowed),
            ))?;
        }
    }
    if !blobs.is_empty() {
        return Err(invalid("unexpected mail journal blob data").into());
    }
    Ok(())
}

// JSON.stringify escapes lone UTF-16 surrogates. SQLite's JS driver binds
// those same code units as U+FFFD, while serde_json rejects the escapes.
pub(crate) fn normalize_utf16(json: &[u8]) -> Cow<'_, [u8]> {
    fn code_unit(at: &[u8]) -> Option<u16> {
        let hex = at.strip_prefix(br"\u")?.get(..4)?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    }

    let mut index = 0;
    let mut fixed: Option<Vec<u8>> = None;
    while let Some(slash) = json[index..].iter().position(|byte| *byte == b'\\') {
        index += slash;
        match code_unit(&json[index..]) {
            Some(0xd800..=0xdbff)
                if matches!(code_unit(&json[index + 6..]), Some(0xdc00..=0xdfff)) =>
            {
                index += 12;
            }
            Some(0xd800..=0xdfff) => {
                fixed.get_or_insert_with(|| json.to_vec())[index..index + 6]
                    .copy_from_slice(br"\ufffd");
                index += 6;
            }
            _ => index = (index + 2).min(json.len()),
        }
    }
    fixed.map_or(Cow::Borrowed(json), Cow::Owned)
}
