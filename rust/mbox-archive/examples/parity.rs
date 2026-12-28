#![forbid(unsafe_code)]

use morrow_mail_storage::Storage;
use morrow_mbox_archive::{content_key, export, import, reader, Checkpoint};
use serde::{
    ser::{SerializeMap, SerializeSeq},
    Deserialize, Serialize, Serializer,
};
use serde_json::{json, Value};
use std::{
    cell::Cell,
    fmt::Debug,
    io::{self, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request<'a> {
    Export {
        sources: Vec<export::Source>,
        originals: Vec<Option<export::Original>>,
        proof: Option<String>,
        frame: Option<Frame>,
        verify: Option<Vec<Verification>>,
    },
    Eml {
        raw: Vec<u8>,
        size: u64,
        selected: String,
        observed: String,
    },
    Select {
        format: import::Format,
        candidates: Vec<import::Candidate>,
    },
    Target {
        format: import::Format,
        saved: Option<(&'a str, Option<import::Variant>)>,
        destination: Option<&'a str>,
        variant: Option<&'a str>,
    },
    Progress {
        #[serde(default)]
        format: import::Format,
        files: Vec<import::FileCheckpoint>,
        commit: Option<(usize, u64, u64)>,
    },
    Resume {
        file: import::FileCheckpoint,
        sha: &'a str,
        #[serde(borrow)]
        evidence: import::SnapshotEvidence<'a>,
        recheck: &'a str,
    },
}

#[derive(Deserialize)]
struct Frame {
    index: usize,
    latest: Option<export::Original>,
    raw: Vec<u8>,
}

#[derive(Deserialize)]
struct Verification {
    raw: Option<Vec<u8>>,
    flags_clear: bool,
}

fn helper(executable: &str, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new(executable)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    output.stdout
}

fn outcome<E: Debug>(result: Result<Value, E>) -> Value {
    result.unwrap_or_else(|error| json!({"error": format!("{error:?}")}))
}

fn check_export(
    sources: &[export::Source],
    originals: &[Option<export::Original>],
    proof: Option<String>,
    frame: Option<Frame>,
    verify: Option<Vec<Verification>>,
    frame_bin: &str,
) -> Result<Value, export::Error> {
    let review = export::review(sources, originals)?;
    let save = proof
        .as_deref()
        .map(|proof| review.authorize(proof))
        .transpose()?;
    if let Some(input) = frame {
        let frame = save.ok_or(export::Error::ReviewChanged)?.frame(
            input.index,
            input.latest.as_ref(),
            &input.raw,
        )?;
        let reply = helper(frame_bin, &[], frame.body());
        return Ok(json!(frame.parts(&reply)?.concat()));
    }
    if let Some(entries) = verify {
        save.ok_or(export::Error::ReviewChanged)?
            .verify(entries.into_iter().map(|entry| {
                entry
                    .raw
                    .map(|raw| (raw, entry.flags_clear))
                    .ok_or(reader::Error::Format)
            }))?;
        return Ok(json!(true));
    }
    Ok(
        json!({ "items": review.items(), "proof": review.proof(), "totalBytes": review.total_bytes() }),
    )
}

fn run(request: Request<'_>, frame_bin: &str, eml_bin: &str) -> Value {
    match request {
        Request::Export {
            sources,
            originals,
            proof,
            frame,
            verify,
        } => outcome(check_export(
            &sources, &originals, proof, frame, verify, frame_bin,
        )),
        Request::Eml {
            raw,
            size,
            selected,
            observed,
        } => outcome((|| {
            let source = import::EmlSource::new(size, &selected)?;
            source.check(true, &observed)?;
            let preview = source.preview(&raw)?;
            let (mode, bytes) = preview.request();
            let reply = helper(eml_bin, &[mode], bytes);
            let original = preview.recognize(&reply)?;
            Ok::<_, import::Error>(json!({"key": content_key(original), "size": original.len()}))
        })()),
        Request::Select { format, candidates } => {
            outcome(import::select(format, &candidates).map(|files| json!(files)))
        }
        Request::Target {
            format,
            saved,
            destination,
            variant,
        } => {
            let saved = saved.map(|(destination, variant)| import::Target {
                destination,
                variant,
            });
            outcome(
                import::target(format, saved, destination, variant).map(|target| {
                    json!([
                        target.destination,
                        target.variant.map(|variant| match variant {
                            import::Variant::Mboxrd => "mboxrd",
                            import::Variant::Mboxo => "mboxo",
                        })
                    ])
                }),
            )
        }
        Request::Progress {
            format,
            mut files,
            commit,
        } => outcome((|| {
            if let Some((index, start, end)) = commit {
                files[index] = files[index].commit(format, start, end)?;
            }
            let progress = import::progress(format, &files)?;
            let next: Result<Vec<_>, _> = files
                .iter()
                .map(|file| file.next(format).map(|next| format!("{next:?}")))
                .collect();
            Ok::<_, import::Error>(
                json!({"totalBytes": progress.total_bytes, "consumedBytes": progress.consumed_bytes,
                "remaining": progress.remaining, "snapshotBytesNeeded": progress.snapshot_bytes_needed, "next": next?}),
            )
        })()),
        Request::Resume {
            file,
            sha,
            evidence,
            recheck,
        } => outcome((|| {
            let snapshot = import::verify_snapshot(file, sha, evidence)?;
            snapshot.check(recheck)?;
            Ok::<_, import::Error>(json!(snapshot.offset))
        })()),
    }
}

fn replay(args: &[String]) -> morrow_mail_storage::Result<Value> {
    let store = Storage::open(Path::new(&args[2]))?;
    let generation: String = store.query_row(
        "SELECT generation FROM morrow_storage WHERE id=1",
        [],
        |r| r.get(0),
    )?;
    let before = Checkpoint {
        generation: &args[3],
        sequence: args[4].parse()?,
    };
    let recovered = Checkpoint {
        generation: &generation,
        sequence: store.sequence(),
    };
    let transactions = before
        .replayed_transactions(recovered)
        .ok_or("invalid recovered archive checkpoint")?;
    let count: i64 = store.query_row("SELECT count(*) FROM originals", [], |r| r.get(0))?;
    let mut originals = Vec::new();
    for id in 1..=count {
        originals.push(store.query_row(
            "SELECT offset, content_key, raw FROM originals WHERE id=?",
            [id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            },
        )?);
    }
    Ok(json!({"transactions": transactions, "sequence": store.sequence(), "originals": originals}))
}

#[derive(Serialize)]
struct SerializedEntry {
    end: u64,
    failure: &'static str,
    raw: Option<Vec<u8>>,
    start: u64,
}

struct EntriesSeq<'a, I> {
    iter: Cell<Option<I>>,
    error: &'a Cell<Option<&'static str>>,
}

impl<I> Serialize for EntriesSeq<'_, I>
where
    I: Iterator<Item = Result<reader::Entry, reader::Error>>,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let iter = self.iter.take().expect("entries iterator consumed once");
        let mut seq = serializer.serialize_seq(None)?;
        for result in iter {
            match result {
                Ok(entry) => seq.serialize_element(&SerializedEntry {
                    end: entry.end,
                    failure: entry.failure.map_or("", reader::Failure::message),
                    raw: entry.raw,
                    start: entry.start,
                })?,
                Err(failure) => self.error.set(Some(failure.code())),
            }
        }
        seq.end()
    }
}

struct EntriesResponse<I> {
    iter: Cell<Option<I>>,
}

impl<I> Serialize for EntriesResponse<I>
where
    I: Iterator<Item = Result<reader::Entry, reader::Error>>,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let error = Cell::new(None);
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry(
            "entries",
            &EntriesSeq {
                iter: Cell::new(self.iter.take()),
                error: &error,
            },
        )?;
        map.serialize_entry("error", &error.get())?;
        map.end()
    }
}

fn write_entries<W: Write>(
    writer: &mut W,
    raw: &[u8],
    offsets: &[usize],
    start: usize,
    variant: import::Variant,
) -> morrow_mail_storage::Result<()> {
    let mut cursor = start;
    let mut lines = Vec::with_capacity(offsets.len() + 1);
    for &end in offsets {
        lines.push(Ok(&raw[cursor..=end]));
        cursor = end + 1;
    }
    if cursor != raw.len() {
        lines.push(Ok(&raw[cursor..]));
    }
    let response = EntriesResponse {
        iter: Cell::new(Some(reader::entries(
            lines.into_iter(),
            start as u64,
            variant,
        ))),
    };
    serde_json::to_writer(&mut *writer, &response)?;
    writer.write_all(b"\n")?;
    Ok(())
}

#[derive(Deserialize)]
struct EntriesRequest {
    raw: Vec<u8>,
    offsets: Vec<usize>,
    start: usize,
    variant: import::Variant,
}

#[derive(Deserialize)]
struct OpTag<'a> {
    op: &'a str,
}

fn starts_with_entries_op(mut bytes: &[u8]) -> bool {
    let skip_ws = |s: &mut &[u8]| {
        while let Some((&b, rest)) = s.split_first() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                *s = rest;
            } else {
                break;
            }
        }
    };
    let eat = |s: &mut &[u8], prefix: &[u8]| -> bool {
        skip_ws(s);
        match s.strip_prefix(prefix) {
            Some(rest) => {
                *s = rest;
                true
            }
            None => false,
        }
    };
    if !(eat(&mut bytes, b"{")
        && eat(&mut bytes, b"\"op\"")
        && eat(&mut bytes, b":")
        && eat(&mut bytes, b"\"entries\""))
    {
        return false;
    }
    skip_ws(&mut bytes);
    matches!(bytes.first(), Some(b',' | b'}'))
}

fn stream_entries_stdout(req: EntriesRequest) -> morrow_mail_storage::Result<()> {
    let stdout = io::stdout();
    let mut out = io::BufWriter::with_capacity(64 * 1024, stdout.lock());
    write_entries(&mut out, &req.raw, &req.offsets, req.start, req.variant)?;
    out.flush()?;
    Ok(())
}

fn main() -> morrow_mail_storage::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    if args[1] == "replay" {
        let output = replay(&args)?;
        println!("{output}");
        return Ok(());
    }
    let mut input = Vec::new();
    io::stdin().lock().read_to_end(&mut input)?;
    if starts_with_entries_op(&input)
        || matches!(
            serde_json::from_slice::<OpTag<'_>>(&input),
            Ok(OpTag { op: "entries" })
        )
    {
        let req: EntriesRequest = serde_json::from_slice(&input)?;
        drop(input);
        return stream_entries_stdout(req);
    }
    let output = run(serde_json::from_slice(&input)?, &args[1], &args[2]);
    println!("{output}");
    Ok(())
}
