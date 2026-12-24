#![forbid(unsafe_code)]

use rusqlite::types::ValueRef;
use rusqlite::{params_from_iter, Connection, OpenFlags, ToSql};
use serde::Deserialize;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
const MAX_REPLY_ROWS: usize = 2048;
const BUSY_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Binding {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    sql: String,
    bindings: Vec<Binding>,
}

struct BoundedOutput<W> {
    writer: W,
    remaining: usize,
}

impl<W: Write> Write for BoundedOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::Error::other("message reply exceeds 4 MiB"));
        }
        let written = self.writer.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

#[cfg(any(windows, test))]
fn strip_windows_verbatim_str(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        PathBuf::from(raw)
    }
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(raw) = path.to_str() {
        return strip_windows_verbatim_str(raw);
    }
    path
}

fn apply_nofollow_flags(opts: &mut fs::OpenOptions) {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0104); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o100000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let _ = opts;
}

fn check_dir_no_symlink(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
        return Err("database parent directory must not be a symlink or reparse point".into());
    }
    Ok(())
}

fn check_regular_single_link(meta: &fs::Metadata) -> Result<(), Box<dyn std::error::Error>> {
    if !meta.is_file() || meta.file_type().is_symlink() || is_reparse_point(meta) {
        return Err("database file must be a regular non-symlink file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err("hard-linked database files are not permitted".into());
        }
    }
    Ok(())
}

fn open_readonly_sqlite_nofollow(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    let file_name = path
        .file_name()
        .ok_or("working database path must include a file name")?;
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("parent directory traversal is not permitted".into());
    }

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    check_dir_no_symlink(parent)?;
    let canon_dir = strip_windows_verbatim(fs::canonicalize(parent)?);
    check_dir_no_symlink(&canon_dir)?;

    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar_name = file_name.to_os_string();
        sidecar_name.push(suffix);
        let sidecar = canon_dir.join(sidecar_name);
        match fs::symlink_metadata(&sidecar) {
            Ok(meta) => check_regular_single_link(&meta)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    let safe_db = canon_dir.join(file_name);
    let lmeta = fs::symlink_metadata(&safe_db)?;
    check_regular_single_link(&lmeta)?;

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    apply_nofollow_flags(&mut opts);
    let file = opts.open(&safe_db)?;
    let fmeta = file.metadata()?;
    check_regular_single_link(&fmeta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return Err("working database path changed while opening".into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if fmeta.creation_time() != lmeta.creation_time() || fmeta.len() != lmeta.len() {
            return Err("working database path changed while opening".into());
        }
    }
    drop(file);

    let connection = Connection::open_with_flags(
        &safe_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    connection.pragma_update(None, "trusted_schema", false)?;
    Ok(connection)
}

fn parse_single_arg<I>(mut args: I) -> Result<OsString, Box<dyn std::error::Error>>
where
    I: Iterator<Item = OsString>,
{
    let path = args.next().ok_or("missing working database path")?;
    if args.next().is_some() {
        return Err("unexpected extra arguments".into());
    }
    Ok(path)
}

fn parse_request<R: Read>(reader: R) -> Result<Request, Box<dyn std::error::Error>> {
    let mut req_bytes = Vec::new();
    reader
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut req_bytes)?;
    if req_bytes.is_empty() || req_bytes.len() > MAX_REQUEST_BYTES {
        return Err("invalid query request size".into());
    }
    let request: Request = serde_json::from_slice(&req_bytes)?;
    for binding in &request.bindings {
        if let Binding::Real(value) = binding {
            if !value.is_finite() {
                return Err("non-finite float binding is not permitted".into());
            }
        }
    }
    Ok(request)
}

fn execute_readonly_query(
    connection: &Connection,
    request: &Request,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    // SQL is built by the host mail database. The renderer supplies only bound values.
    let mut statement = connection.prepare(&request.sql)?;
    if !statement.readonly() {
        return Err("expected a read-only statement".into());
    }
    let columns = statement.column_count();
    let bindings = request.bindings.iter().map(|binding| -> &dyn ToSql {
        match binding {
            Binding::Null => &rusqlite::types::Null,
            Binding::Integer(number) => number,
            Binding::Real(number) => number,
            Binding::Text(text) => text,
        }
    });
    let mut rows = statement.query(params_from_iter(bindings))?;
    let mut output = BoundedOutput {
        writer: Vec::new(),
        remaining: MAX_REPLY_BYTES,
    };
    output.write_all(b"[")?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        if count == MAX_REPLY_ROWS {
            return Err("message reply exceeds 2048 rows".into());
        }
        if count != 0 {
            output.write_all(b",")?;
        }
        output.write_all(b"[")?;
        for column in 0..columns {
            if column != 0 {
                output.write_all(b",")?;
            }
            match row.get_ref(column)? {
                ValueRef::Null => output.write_all(b"null")?,
                ValueRef::Integer(value) => serde_json::to_writer(&mut output, &value)?,
                ValueRef::Real(value) if value.is_finite() => {
                    serde_json::to_writer(&mut output, &value)?
                }
                ValueRef::Text(value) => {
                    serde_json::to_writer(&mut output, std::str::from_utf8(value)?)?
                }
                _ => return Err("unsupported message value".into()),
            }
        }
        output.write_all(b"]")?;
        count += 1;
    }
    output.write_all(b"]")?;
    Ok(output.writer)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = parse_single_arg(std::env::args_os().skip(1))?;
    let connection = open_readonly_sqlite_nofollow(Path::new(&path))?;
    let request = parse_request(io::stdin().lock())?;
    let reply = execute_readonly_query(&connection, &request)?;
    drop(connection);
    let mut stdout = io::stdout().lock();
    stdout.write_all(&reply)?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "morrow-cached-mail-page-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn create_sample_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)", [])
            .unwrap();
        conn.execute("INSERT INTO items VALUES (1, 'ok')", [])
            .unwrap();
    }

    #[test]
    fn supports_null_integer_real_text_bindings_and_rejects_extra_args() {
        let tmp = TempDir::new("bindings");
        let db = tmp.path.join("cache.sqlite");
        create_sample_db(&db);

        let conn = open_readonly_sqlite_nofollow(&db).unwrap();
        let req = parse_request(
            br#"{"sql":"SELECT ?1 IS NULL, ?2, ?3, ?4","bindings":[null, 7, 1.5, "hi"]}"#.as_slice(),
        )
        .unwrap();
        let bytes = execute_readonly_query(&conn, &req).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json, serde_json::json!([[1, 7, 1.5, "hi"]]));

        assert!(parse_single_arg([OsString::from("a.sqlite"), OsString::from("--extra")].into_iter()).is_err());
    }

    #[test]
    fn rejects_oversized_stdin_trailing_garbage_and_unknown_fields() {
        let base = r#"{"sql":"SELECT 1","bindings":[]}"#;
        let mut oversized = base.as_bytes().to_vec();
        oversized.resize(MAX_REQUEST_BYTES, b' ');
        oversized.extend_from_slice(b"TRAILING_GARBAGE");
        assert!(parse_request(oversized.as_slice()).is_err());

        let trailing = br#"{"sql":"SELECT 1","bindings":[]} GARBAGE"#;
        assert!(parse_request(trailing.as_slice()).is_err());

        let unknown = br#"{"sql":"SELECT 1","bindings":[],"extra":1}"#;
        assert!(parse_request(unknown.as_slice()).is_err());

        assert!(parse_request([].as_slice()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_hardlink_and_symlinked_sidecar() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("unix-guards");
        let real = tmp.path.join("real.sqlite");
        create_sample_db(&real);

        let sym = tmp.path.join("sym.sqlite");
        symlink(&real, &sym).unwrap();
        assert!(open_readonly_sqlite_nofollow(&sym).is_err());

        let hard = tmp.path.join("hard.sqlite");
        fs::hard_link(&real, &hard).unwrap();
        assert!(open_readonly_sqlite_nofollow(&hard).is_err());
        fs::remove_file(&hard).unwrap();

        let sidecar_target = tmp.path.join("outside.journal");
        fs::write(&sidecar_target, b"journal").unwrap();
        let journal_link = tmp.path.join("real.sqlite-journal");
        symlink(&sidecar_target, &journal_link).unwrap();
        assert!(open_readonly_sqlite_nofollow(&real).is_err());
    }

    #[test]
    fn strips_windows_verbatim_and_unc_prefixes() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\mail\cache.sqlite"),
            PathBuf::from(r"C:\mail\cache.sqlite")
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\fileserver\mail\cache.sqlite"),
            PathBuf::from(r"\\fileserver\mail\cache.sqlite")
        );
        assert_eq!(
            strip_windows_verbatim_str("/var/mail/cache.sqlite"),
            PathBuf::from("/var/mail/cache.sqlite")
        );
    }
}
