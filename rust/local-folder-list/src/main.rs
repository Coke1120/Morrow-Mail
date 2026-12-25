#![forbid(unsafe_code)]

use morrow_fs_guard::sqlite::{open_sqlite_guarded, SqliteOpenOptions, SqliteSidecarMode};
use rusqlite::{Connection, MAIN_DB};
use serde::Serialize;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const MAX_DEV_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const BUSY_TIMEOUT_MS: u64 = 5_000;

#[derive(Serialize)]
struct FolderRow {
    id: String,
    name: String,
    parent_id: Option<String>,
    system: i64,
    total: i64,
    unread: i64,
}

fn configure_readonly_connection(connection: &Connection) -> Result<(), Box<dyn std::error::Error>> {
    connection.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    connection.pragma_update(None, "trusted_schema", false)?;
    Ok(())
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
        .ok_or("archive path must include a valid UTF-8 file name")?;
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
    let connection = open_sqlite_guarded(&abs_parent, file_name, &opts)?;
    if connection.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? != 1 {
        return Err("unsupported archive version".into());
    }
    Ok(connection)
}

fn open_dev_snapshot_from_reader<R: Read>(
    reader: R,
) -> Result<Connection, Box<dyn std::error::Error>> {
    // No database path reaches SQLite in the native fixture, including for journal access.
    let mut bytes = Vec::new();
    reader
        .take(MAX_DEV_SNAPSHOT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > MAX_DEV_SNAPSHOT_BYTES {
        return Err("invalid development snapshot size".into());
    }
    let mut snapshot = Connection::open_in_memory()?;
    snapshot.deserialize_read_exact(MAIN_DB, &bytes[..], bytes.len(), true)?;
    configure_readonly_connection(&snapshot)?;
    if snapshot.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? != 1 {
        return Err("unsupported development archive version".into());
    }
    Ok(snapshot)
}

fn parse_single_arg<I>(mut args: I) -> Result<OsString, Box<dyn std::error::Error>>
where
    I: Iterator<Item = OsString>,
{
    let source = args.next().ok_or("missing archive path")?;
    if args.next().is_some() {
        return Err("unexpected extra arguments".into());
    }
    Ok(source)
}

fn write_folder_rows<W: Write>(
    connection: &Connection,
    mut output: W,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep the grouping and SQLite collation in sync with host/mail/local-folders.js.
    let mut statement = connection.prepare(
        "SELECT f.id, f.name, f.parent_id, f.system, COUNT(m.id), COALESCE(SUM(m.unread),0)
         FROM folders f LEFT JOIN messages m ON m.folder_id=f.id
         GROUP BY f.id ORDER BY f.system DESC,f.name COLLATE NOCASE",
    )?;
    if !statement.readonly() {
        return Err("expected a read-only statement".into());
    }
    let rows = statement.query_map([], |row| {
        Ok(FolderRow {
            id: row.get(0)?,
            name: row.get(1)?,
            parent_id: row.get(2)?,
            system: row.get(3)?,
            total: row.get(4)?,
            unread: row.get(5)?,
        })
    })?;

    output.write_all(b"[")?;
    for (index, row) in rows.enumerate() {
        if index > 0 {
            output.write_all(b",")?;
        }
        serde_json::to_writer(&mut output, &row?)?;
    }
    output.write_all(b"]")?;
    output.flush()?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = parse_single_arg(std::env::args_os().skip(1))?;
    let connection = if source == "--dev-snapshot-stdin" {
        open_dev_snapshot_from_reader(io::stdin().lock())?
    } else {
        open_readonly_sqlite_nofollow(Path::new(&source))?
    };

    let output = io::BufWriter::new(io::stdout().lock());
    write_folder_rows(&connection, output)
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
                "morrow-local-folder-list-{label}-{}-{unique}",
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

    fn create_valid_archive(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT, parent_id TEXT, system INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, folder_id TEXT, unread INTEGER);
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
             INSERT INTO messages VALUES ('m1', 'local-folder:archive', 1);",
        )
        .unwrap();
    }

    #[test]
    fn opens_valid_archive_and_rejects_extra_args_and_wrong_version() {
        let tmp = TempDir::new("valid");
        let db = tmp.path.join("archive.sqlite");
        create_valid_archive(&db);

        let conn = open_readonly_sqlite_nofollow(&db).unwrap();
        let mut out = Vec::new();
        write_folder_rows(&conn, &mut out).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json[0]["id"], "local-folder:archive");
        assert_eq!(json[0]["total"], 1);
        assert_eq!(json[0]["unread"], 1);

        assert!(parse_single_arg([OsString::from("a.sqlite"), OsString::from("--extra")].into_iter()).is_err());

        let wrong_ver = tmp.path.join("wrong-ver.sqlite");
        let conn_v0 = Connection::open(&wrong_ver).unwrap();
        conn_v0.execute("CREATE TABLE t (x INTEGER)", []).unwrap();
        drop(conn_v0);
        assert!(open_readonly_sqlite_nofollow(&wrong_ver).is_err());
    }

    #[test]
    fn rejects_parent_traversal_and_dev_snapshot_roundtrip_works() {
        let tmp = TempDir::new("snapshot");
        let db = tmp.path.join("archive.sqlite");
        create_valid_archive(&db);
        let bytes = fs::read(&db).unwrap();

        let conn = open_dev_snapshot_from_reader(&bytes[..]).unwrap();
        let mut out = Vec::new();
        write_folder_rows(&conn, &mut out).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json[0]["name"], "Archive");

        let traversal = tmp.path.join("..").join("archive.sqlite");
        assert!(open_readonly_sqlite_nofollow(&traversal).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_hardlink_and_symlinked_sidecar() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("unix-guards");
        let real = tmp.path.join("real.sqlite");
        create_valid_archive(&real);

        let sym = tmp.path.join("sym.sqlite");
        symlink(&real, &sym).unwrap();
        assert!(open_readonly_sqlite_nofollow(&sym).is_err());

        let hard = tmp.path.join("hard.sqlite");
        fs::hard_link(&real, &hard).unwrap();
        assert!(open_readonly_sqlite_nofollow(&hard).is_err());
        fs::remove_file(&hard).unwrap();

        let sidecar_target = tmp.path.join("outside.wal");
        fs::write(&sidecar_target, b"wal").unwrap();
        let wal_link = tmp.path.join("real.sqlite-wal");
        symlink(&sidecar_target, &wal_link).unwrap();
        assert!(open_readonly_sqlite_nofollow(&real).is_err());
    }

    #[test]
    fn strips_windows_verbatim_and_unc_prefixes() {
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\C:\mail\archive.sqlite"),
            Some(r"C:\mail\archive.sqlite".to_owned())
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\UNC\fileserver\mail\archive.sqlite"),
            Some(r"\\fileserver\mail\archive.sqlite".to_owned())
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str(r"\\?\unc\fileserver\mail\archive.sqlite"),
            Some(r"\\fileserver\mail\archive.sqlite".to_owned())
        );
        assert_eq!(
            morrow_fs_guard::strip_windows_verbatim_str("/var/mail/archive.sqlite"),
            None
        );
    }
}
