#![cfg(any(unix, all(windows, target_arch = "x86_64")))]

use morrow_desktop_runtime::{paths, settings};
use rusqlite::{params, Connection, OpenFlags};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

const MARKER: &str = ".morrow-startup-upgrade-fixture";
const DB: &str = "fixture.sqlite";
const BACKUP: &str = "legacy-backup.sqlite";
const ROWS: usize = 130;
const SEARCH: &str = "Café";
const SETTINGS: &str = r#"{"theme":"dark","remoteImages":false}"#;

struct Fixture(tempfile::TempDir);

fn messages(index: usize) -> (Option<&'static str>, Option<&'static str>, i64) {
    [
        (None, None, 0),
        (Some(""), Some(" \u{feff}\t"), 0),
        (None, Some("\u{200b}"), 1),
        (Some("<p>合成</p>"), None, 1),
        (None, Some(SEARCH), 1),
    ][index % 5]
}

impl Fixture {
    fn new(count: usize) -> Self {
        #[cfg(windows)]
        let (parent, prefix) = (
            dirs::data_local_dir().unwrap().join("Temp"),
            "morrow-startup-upgrade-",
        );
        #[cfg(unix)]
        let (parent, prefix) = (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("target"),
            "startup-upgrade-",
        );
        fs::create_dir_all(&parent).unwrap();
        let mut directory = tempfile::Builder::new();
        directory.prefix(prefix).rand_bytes(6);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            directory.permissions(fs::Permissions::from_mode(0o700));
        }
        let fixture = Self(
            directory
                .tempdir_in(parent.canonicalize().unwrap())
                .unwrap(),
        );
        let mut db = Connection::open(fixture.path(BACKUP)).unwrap();
        db.execute_batch(
            "CREATE TABLE messages (id TEXT PRIMARY KEY, html_body TEXT, text_body TEXT);
             CREATE TABLE message_fts_meta (meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL,
               PRIMARY KEY (term, message_id, field));
             INSERT INTO message_fts_meta VALUES ('version', 'legacy');",
        )
        .unwrap();
        let txn = db.transaction().unwrap();
        for index in 0..count {
            let (html, text, _) = messages(index);
            let id = format!("synthetic-{index:03}");
            txn.execute(
                "INSERT INTO messages VALUES (?, ?, ?)",
                params![id, html, text],
            )
            .unwrap();
            txn.execute(
                "INSERT INTO message_fts_doc VALUES (?, '', '', ?)",
                params![id, text.unwrap_or_default()],
            )
            .unwrap();
            if text == Some(SEARCH) {
                txn.execute("INSERT INTO message_fts VALUES ('cafe', ?, 'body')", [&id])
                    .unwrap();
            }
        }
        txn.commit().unwrap();
        db.close().unwrap();
        fs::copy(fixture.path(BACKUP), fixture.path(DB)).unwrap();
        let mut mode = fs::metadata(fixture.path(BACKUP)).unwrap().permissions();
        mode.set_readonly(true);
        fs::set_permissions(fixture.path(BACKUP), mode).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::metadata(fixture.path(DB)).unwrap();
            fs::write(
                fixture.path(MARKER),
                format!(
                    "morrow-startup-upgrade-fixture-v1\n{}:{}\n",
                    meta.dev(),
                    meta.ino(),
                ),
            )
            .unwrap();
        }
        #[cfg(windows)]
        {
            for suffix in ["-journal", "-wal", "-shm"] {
                fs::File::create_new(fixture.path(&format!("{DB}{suffix}"))).unwrap();
            }
            let sealed = fixture.command().arg("--seal").output().unwrap();
            assert!(
                sealed.status.success(),
                "{}",
                String::from_utf8_lossy(&sealed.stderr)
            );
        }
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_morrow-startup-upgrade-fixture"));
        command
            .current_dir(self.0.path())
            .env("SQLITE_TMPDIR", self.0.path())
            .env_remove("MORROW_STARTUP_FIXTURE_PRECOMMIT");
        command
    }

    fn inspect(&self, count: usize, committed: Option<usize>) {
        let db =
            Connection::open_with_flags(self.path(DB), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(scalar::<String>(&db, "PRAGMA integrity_check"), "ok");
        let has_body = scalar::<bool>(
            &db,
            "SELECT EXISTS (SELECT 1
            FROM pragma_table_info('messages') WHERE name = 'has_body')",
        );
        assert_eq!(has_body, committed.is_some());

        let flag = if has_body { "has_body" } else { "NULL" };
        let mut query = db
            .prepare(&format!(
                "SELECT id, html_body, text_body, {flag}, subject, sender, body
             FROM messages JOIN message_fts_doc ON id = message_id ORDER BY id"
            ))
            .unwrap();
        let mut rows = query.query([]).unwrap();
        for index in 0..count {
            let row = rows.next().unwrap().unwrap();
            let (html, text, flag) = messages(index);
            assert_eq!(
                row.get::<_, String>(0).unwrap(),
                format!("synthetic-{index:03}")
            );
            assert_eq!(row.get::<_, Option<String>>(1).unwrap().as_deref(), html);
            assert_eq!(row.get::<_, Option<String>>(2).unwrap().as_deref(), text);
            let expected_flag = committed.filter(|n| index < *n).map(|_| flag);
            assert_eq!(row.get::<_, Option<i64>>(3).unwrap(), expected_flag);
            assert_eq!(row.get::<_, String>(4).unwrap(), "");
            assert_eq!(row.get::<_, String>(5).unwrap(), "");
            assert_eq!(row.get::<_, String>(6).unwrap(), text.unwrap_or_default());
        }
        assert!(rows.next().unwrap().is_none());
        assert_eq!(
            scalar::<i64>(&db, "SELECT count(*) FROM messages"),
            count as i64
        );
        assert_eq!(
            scalar::<i64>(&db, "SELECT count(*) FROM message_fts_doc"),
            count as i64
        );
        assert_eq!(
            scalar::<i64>(&db, "SELECT count(*) FROM message_fts_meta"),
            1
        );
        assert_eq!(
            scalar::<String>(
                &db,
                "SELECT meta_value FROM message_fts_meta WHERE meta_key = 'version'"
            ),
            "legacy"
        );

        let terms = morrow_sqlite_fts::index_terms("CAFÉ");
        assert_eq!(terms, ["cafe"]);
        let mut query = db
            .prepare("SELECT message_id, term, field FROM message_fts ORDER BY message_id")
            .unwrap();
        let mut rows = query.query([]).unwrap();
        for index in (4..count).step_by(5) {
            let row = rows.next().unwrap().unwrap();
            assert_eq!(
                row.get::<_, String>(0).unwrap(),
                format!("synthetic-{index:03}")
            );
            assert_eq!(row.get::<_, String>(1).unwrap(), terms[0]);
            assert_eq!(row.get::<_, String>(2).unwrap(), "body");
        }
        assert!(rows.next().unwrap().is_none());
    }
}

fn scalar<T: rusqlite::types::FromSql>(db: &Connection, sql: &str) -> T {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[cfg(windows)]
impl Drop for Fixture {
    fn drop(&mut self) {
        let path = self.path(BACKUP);
        if let Ok(metadata) = fs::metadata(&path) {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
        }
    }
}

struct Writer {
    child: Child,
    output: Receiver<String>,
}

impl Writer {
    fn start(fixture: &Fixture, pending: usize, precommit: bool) -> Self {
        let mut command = fixture.command();
        if precommit {
            command.env("MORROW_STARTUP_FIXTURE_PRECOMMIT", "1");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let writer = Self { child, output };
        assert_eq!(
            writer.line().as_deref(),
            Some(format!("pending {pending}").as_str())
        );
        writer
    }

    fn line(&self) -> Option<String> {
        match self.output.recv_timeout(Duration::from_secs(20)) {
            Ok(line) => Some(line),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(error) => panic!("Writer protocol: {error}"),
        }
    }

    fn batch(line: &str, phase: &str) -> usize {
        let changed: usize = line.strip_prefix(phase).unwrap().parse().unwrap();
        assert!((1..=64).contains(&changed));
        changed
    }

    fn finish(mut self, pending: usize) {
        let mut updated = 0;
        while let Some(line) = self.line() {
            updated += Self::batch(&line, "batch ");
            self.child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"continue\n")
                .unwrap();
        }
        assert!(self.child.wait().unwrap().success());
        assert_eq!(updated, pending);
    }

    fn interrupt(mut self, phase: &str) -> usize {
        let changed = Self::batch(&self.line().unwrap(), phase);
        self.child.kill().unwrap();
        assert!(!self.child.wait().unwrap().success());
        changed
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn clean_profile_defaults_and_first_message() {
    let fixture = Fixture::new(0);
    let profile = fixture.0.path().to_str().unwrap();
    let platform = if cfg!(windows) {
        paths::Platform::Win32
    } else if cfg!(target_os = "macos") {
        paths::Platform::Darwin
    } else {
        paths::Platform::Other
    };
    let resolved = paths::resolve(
        platform,
        profile,
        &paths::Environment {
            morrow_user_data: Some(profile),
            ..Default::default()
        },
        None,
        None,
    );
    assert_eq!(Path::new(&resolved.user_data), fixture.0.path());
    assert!(!fixture.path("settings.json").exists());
    assert_eq!(settings::recover(None)["theme"], "light");
    Writer::start(&fixture, 0, false).finish(0);
    fixture.inspect(0, Some(0));
    let db = Connection::open(fixture.path(DB)).unwrap();
    db.execute(
        "INSERT INTO messages (id, text_body) VALUES ('new', '合成')",
        [],
    )
    .unwrap();
    assert_eq!(scalar::<i64>(&db, "SELECT has_body FROM messages"), 1);
    db.execute("UPDATE messages SET text_body = ''", [])
        .unwrap();
    assert_eq!(scalar::<i64>(&db, "SELECT has_body FROM messages"), 0);
}

#[test]
fn legacy_profile_resumes_then_restores_original() {
    let fixture = Fixture::new(ROWS);
    let backup = fs::read(fixture.path(BACKUP)).unwrap();
    let settings_path = fixture.path("settings.json");
    fs::write(&settings_path, SETTINGS).unwrap();
    fixture.inspect(ROWS, None);

    let committed = Writer::start(&fixture, ROWS, false).interrupt("batch ");
    fixture.inspect(ROWS, Some(committed));
    let db = Connection::open(fixture.path(DB)).unwrap();
    #[cfg(windows)]
    assert_eq!(
        scalar::<String>(&db, "PRAGMA journal_mode = TRUNCATE"),
        "truncate"
    );
    db.execute_batch(
        "CREATE TRIGGER preserve_committed BEFORE UPDATE OF has_body ON messages
        WHEN OLD.has_body IS NOT NULL BEGIN SELECT RAISE(ABORT, 'rewrote a committed row'); END;",
    )
    .unwrap();
    drop(db);
    Writer::start(&fixture, ROWS - committed, false).finish(ROWS - committed);
    fixture.inspect(ROWS, Some(ROWS));
    let upgraded = fs::read(fixture.path(DB)).unwrap();
    Writer::start(&fixture, 0, false).finish(0);
    assert_eq!(fs::read(fixture.path(DB)).unwrap(), upgraded);

    assert_eq!(fs::read(fixture.path(BACKUP)).unwrap(), backup);
    let restored = fixture.path("restored.sqlite");
    fs::write(&restored, &backup).unwrap();
    fs::rename(restored, fixture.path(DB)).unwrap();
    let refused = fixture.command().output().unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr)
        .contains("fixture marker does not match this copy"));
    assert_eq!(fs::read(fixture.path(DB)).unwrap(), backup);
    fixture.inspect(ROWS, None);
    let saved = fs::read_to_string(settings_path).unwrap();
    assert_eq!(saved, SETTINGS);
    assert_eq!(settings::recover(Some(&saved))["theme"], "dark");
    assert_eq!(settings::recover(Some(&saved))["remoteImages"], false);
}

#[test]
fn interrupted_uncommitted_batch_recovers_hot_journal() {
    let fixture = Fixture::new(ROWS);
    Writer::start(&fixture, ROWS, true).interrupt("precommit ");
    let journal = fixture.path("fixture.sqlite-journal");
    let mut header = [0; 12];
    fs::File::open(&journal)
        .unwrap()
        .read_exact(&mut header)
        .unwrap();
    assert_eq!(
        &header[..8],
        &[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]
    );
    assert!((1..u32::MAX).contains(&u32::from_be_bytes(header[8..].try_into().unwrap())));
    Writer::start(&fixture, ROWS, false).finish(ROWS);
    fixture.inspect(ROWS, Some(ROWS));
    #[cfg(unix)]
    assert!(!journal.exists());
    #[cfg(windows)]
    assert_eq!(fs::metadata(journal).unwrap().len(), 0);
}
