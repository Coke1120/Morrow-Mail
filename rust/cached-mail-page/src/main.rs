#![forbid(unsafe_code)]

use morrow_fs_guard::sqlite::{open_sqlite_guarded, SqliteOpenOptions, SqliteSidecarMode};
use rusqlite::types::ValueRef;
use rusqlite::{params_from_iter, Connection, ToSql};
use serde::Deserialize;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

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

fn resolve_parent_dir(parent: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let mut out = if parent.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir()?
    };
    for component in parent.components() {
        match component {
            Component::ParentDir => return Err("parent directory traversal is not permitted".into()),
            Component::CurDir => continue,
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn open_readonly_sqlite_nofollow(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("working database path must include a valid UTF-8 file name")?;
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
    let abs_parent = resolve_parent_dir(parent)?;
    let opts = SqliteOpenOptions::read_only(SqliteSidecarMode::LiveSqlite, BUSY_TIMEOUT_MS);
    Ok(open_sqlite_guarded(&abs_parent, file_name, &opts)?)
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
    use std::fs;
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
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\C:\mail\cache.sqlite"),
            Some(r"C:\mail\cache.sqlite".to_owned())
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\UNC\fileserver\mail\cache.sqlite"),
            Some(r"\\fileserver\mail\cache.sqlite".to_owned())
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\unc\fileserver\mail\cache.sqlite"),
            Some(r"\\fileserver\mail\cache.sqlite".to_owned())
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str("/var/mail/cache.sqlite"),
            None
        );
    }
}
