use std::io::{self, BufRead, Write};

pub fn acknowledge_batches(input: impl BufRead, mut writer: impl Write) -> io::Result<bool> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid startup-upgrade progress",
        )
    };
    let count = |line: &str, prefix| {
        line.strip_prefix(prefix)
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<usize>().ok())
            .ok_or_else(invalid)
    };
    let mut records = input.lines();
    let Some(start) = records.next().transpose()? else {
        return Ok(false);
    };
    let mut remaining = count(&start, "pending ")?;
    let mut output = io::stdout().lock();
    writeln!(output, "{start}")?;
    for record in records {
        let record = record?;
        let changed = count(&record, "batch ")?;
        if !(1..=64).contains(&changed) || changed > remaining {
            return Err(invalid());
        }
        remaining -= changed;
        writeln!(output, "{record}")?;
        writer.write_all(b"continue\n")?;
    }
    Ok(remaining == 0)
}
