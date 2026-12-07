"""Create and verify the disposable archive for the native Local Folders check."""

import argparse
from contextlib import closing
import hashlib
import json
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile


EXPECTED = [
    ("local-folder:archive", "Archive", None, 1, 0, 0),
    ("local-folder:trash", "Trash", None, 1, 0, 0),
    ("alpha", "alpha", None, 0, 0, 0),
    ("zulu", "Zulu", None, 0, 2, 1),
    ("unicode", "香港 🌱 e\u0301", None, 0, 0, 0),
]
FIELDS = ("id", "name", "parent_id", "system", "total", "unread")


def create(profile):
    (profile / "settings.json").write_text('{"theme":"dark"}\n', encoding="utf-8")
    with closing(sqlite3.connect(profile / "local-folders.sqlite")) as db, db:
        db.executescript("""
            PRAGMA user_version = 1;
            PRAGMA foreign_keys = ON;
            CREATE TABLE folders (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT REFERENCES folders(id),
                system INTEGER NOT NULL DEFAULT 0
            );
            CREATE UNIQUE INDEX local_folder_names ON folders(COALESCE(parent_id,''), name COLLATE NOCASE);
            CREATE TABLE messages (
                id TEXT PRIMARY KEY, folder_id TEXT NOT NULL REFERENCES folders(id), info TEXT NOT NULL,
                info_sha TEXT NOT NULL, body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL,
                raw_sha TEXT NOT NULL, raw_size INTEGER NOT NULL, unread INTEGER NOT NULL,
                starred INTEGER NOT NULL, sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL
            );
            CREATE INDEX local_message_folder ON messages(folder_id, sort_ts DESC, id);
            CREATE TABLE attachments (
                message_id TEXT NOT NULL REFERENCES messages(id), id TEXT NOT NULL, data BLOB NOT NULL,
                sha TEXT NOT NULL, PRIMARY KEY(message_id,id)
            );
            CREATE TABLE transfers (
                source_key TEXT NOT NULL, destination TEXT NOT NULL,
                message_id TEXT NOT NULL REFERENCES messages(id), status TEXT NOT NULL,
                detail TEXT NOT NULL DEFAULT '', PRIMARY KEY(source_key,destination)
            );
        """)
        db.executemany("INSERT INTO folders VALUES (?, ?, ?, ?)", (row[:4] for row in reversed(EXPECTED)))
        metadata = b"{}"
        raw = b"Subject: Synthetic\r\n\r\nFixture"
        db.executemany("INSERT INTO messages VALUES (?, 'zulu', ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, 0)", [
            (str(unread), metadata.decode(), digest(metadata), metadata.decode(), digest(metadata),
             raw, digest(raw), len(raw), unread) for unread in (0, 1)
        ])


def digest(data):
    return hashlib.sha256(data).hexdigest()


def inspect(profile):
    temp = Path(tempfile.gettempdir()).resolve(strict=True)
    if (profile.absolute().parent.resolve(strict=True) != temp
            or not profile.name.startswith("morrow-dev-profile-")
            or profile.resolve(strict=True) != temp / profile.name):
        raise SystemExit("Expected a disposable profile directly under the system temp directory")
    database = profile / "local-folders.sqlite"
    if database.resolve(strict=True) != profile.resolve(strict=True) / database.name:
        raise SystemExit("Expected an archive inside the disposable profile")
    for suffix in ("-journal", "-wal", "-shm"):
        sidecar = database.with_name(database.name + suffix)
        if sidecar.exists() or sidecar.is_symlink():
            raise SystemExit("Unexpected SQLite sidecar")
    with closing(sqlite3.connect(database.absolute().as_uri() + "?mode=ro", uri=True)) as db:
        assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert db.execute("PRAGMA foreign_key_check").fetchall() == []
        assert db.execute("PRAGMA user_version").fetchone() == (1,)
    return digest(database.read_bytes())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("create")
    verify = commands.add_parser("verify")
    verify.add_argument("profile", type=Path)
    verify.add_argument("sha256")
    check = commands.add_parser("helper")
    check.add_argument("binary", type=Path)
    stage = commands.add_parser("stage-renderer")
    stage.add_argument("root", type=Path)
    args = parser.parse_args()
    if args.command == "create":
        profile = Path(tempfile.mkdtemp(prefix="morrow-dev-profile-"))
        create(profile)
        print(json.dumps({"profile": str(profile), "sha256": inspect(profile)}))
    elif args.command == "verify":
        assert inspect(args.profile) == args.sha256, "Archive SHA-256 changed"
        print("SQLite integrity and SHA-256 match")
    elif args.command == "stage-renderer":
        source = Path(__file__).resolve().parents[1]
        args.root.mkdir(parents=True)
        for folder in ("renderer", "shared", "resources", "rust/desktop-fixture", "rust/desktop-macos/src"):
            shutil.copytree(source / folder, args.root / folder)
        script = Path(__file__).with_name("check-native-local-folders-renderer.js")
        shutil.copyfile(script, args.root / "renderer" / script.name)
        index = args.root / "renderer/index.html"
        html = index.read_text(encoding="utf-8")
        assert html.count("</body>") == 1
        index.write_text(html.replace("</body>", f'<script src="./{script.name}"></script>\n</body>'),
                         encoding="utf-8")
    else:
        with tempfile.TemporaryDirectory(prefix="morrow-dev-profile-") as directory:
            profile = Path(directory)
            create(profile)
            before = inspect(profile)
            binary = args.binary.resolve(strict=True)
            database = profile / "local-folders.sqlite"
            expected = [dict(zip(FIELDS, row)) for row in EXPECTED]
            assert json.loads(subprocess.check_output([binary, database], timeout=10)) == expected
            result = subprocess.check_output(
                [binary, "--dev-snapshot-stdin"], input=database.read_bytes(), timeout=10
            )
            assert json.loads(result) == expected
            assert inspect(profile) == before
            print("Rust helper matches expected names, ordering and counts; SQLite integrity and SHA-256 unchanged")


if __name__ == "__main__":
    main()
