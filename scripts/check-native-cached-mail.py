"""Launch the unchanged native mail list with a disposable SQLite fixture."""

from contextlib import closing
import hashlib
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile


def seed(profile):
    (profile / "settings.json").write_text('{"theme":"dark","snooze":true}', encoding="utf-8")
    with closing(sqlite3.connect(profile / "cached-mail.sqlite")) as db, db:
        db.execute("""CREATE TABLE messages (
            id TEXT PRIMARY KEY, account_id TEXT COLLATE NOCASE, folder_path TEXT COLLATE NOCASE,
            subject TEXT, from_addr TEXT, date_iso TEXT, list_sort_ts INTEGER,
            unread INTEGER, has_body INTEGER, text_body TEXT
        )""")
        db.executemany("INSERT INTO messages VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", [
            (message_id, account, folder, subject, "sender@example.test", date, stamp, unread, 1,
             {"a": "First archived body — 歸檔 📬", "b": "Earlier filed body — 次序 📬", "c": "Latest archived body — 最近",
              "inbox-message": "Inbox body — 收件匣 🌱"}.get(message_id, "Hidden body"))
            for message_id, account, folder, subject, date, stamp, unread in [
                ("a", "populated", "fixture-archive", "First", "2026-01-01T00:00:00Z", 1767225600000, 0),
                ("b", "populated", "fixture-archive", "次序 📬", "2026-01-02T00:00:00Z", 1767312000000, 1),
                ("c", "populated", "fixture-archive", "Latest", "2026-01-02T00:00:00Z", 1767312000000, 0),
                ("inbox-message", "populated", "fixture-inbox", "收件匣 🌱", "2026-01-04T00:00:00Z", 1767484800000, 0),
                ("foreign", "Populated", "fixture-archive", "Other account", "2026-01-03T00:00:00Z", 1767398400000, 1),
                ("other-folder", "populated", "Fixture-Archive", "Other folder", "2026-01-03T00:00:00Z", 1767398400000, 1),
                ("wrong-inbox-case", "populated", "Fixture-Inbox", "Other Inbox case", "2026-01-04T00:00:00Z", 1767484800000, 0),
            ]
        ])
        db.execute("ALTER TABLE messages ADD COLUMN thread_id TEXT COLLATE NOCASE")
        db.execute("ALTER TABLE messages ADD COLUMN gmail_id TEXT")
        db.execute("ALTER TABLE messages ADD COLUMN snippet TEXT NOT NULL DEFAULT ''")
        db.execute("""UPDATE messages SET
            thread_id = CASE id WHEN 'a' THEN 'a' WHEN 'c' THEN 'c' ELSE 'inbox-message' END,
            snippet = CASE id WHEN 'b' THEN 'Earlier filed reply — 次序 📬' ELSE subject END
        """)
        db.execute("""CREATE TABLE snooze (
            account_id TEXT COLLATE NOCASE NOT NULL, thread_id TEXT NOT NULL, until_iso TEXT NOT NULL,
            PRIMARY KEY (account_id, thread_id)
        )""")
        db.executemany("INSERT INTO snooze VALUES (?, ?, ?)", [
            ("populated", "a", "2099-01-02T00:00:00.000Z"),
            ("populated", "inbox-message", "2099-01-01T00:00:00.000Z"),
            ("populated", "c", "2000-01-01T00:00:00.000Z"),
            ("Populated", "b", "2099-01-01T00:00:00.001Z"),
        ])


def fingerprint(profile):
    assert sorted(path.name for path in profile.iterdir()) == ["cached-mail.sqlite", "settings.json"]
    return hashlib.sha256((profile / "cached-mail.sqlite").read_bytes()).hexdigest()


def main():
    if len(sys.argv) != 2:
        raise SystemExit("Usage: check-native-cached-mail.py NATIVE_LAUNCHER")
    binary = Path(sys.argv[1]).resolve(strict=True)
    source = Path(__file__).resolve().parents[1]
    with tempfile.TemporaryDirectory(prefix="morrow-dev-profile-") as directory, \
            tempfile.TemporaryDirectory(prefix="morrow-renderer-") as staging:
        profile, root = Path(directory), Path(staging)
        seed(profile)
        before = fingerprint(profile)
        for folder in ("renderer", "shared", "resources", "rust/desktop-fixture",
                       "rust/desktop-macos/src", "rust/desktop-windows/src"):
            shutil.copytree(source / folder, root / folder)
        script = "check-native-cached-mail-renderer.js"
        shutil.copyfile(source / "scripts" / script, root / "renderer" / script)
        subprocess.run(["node", source / "scripts/check-native-cached-mail-electron.cjs"],
                       env={**os.environ, "MORROW_NATIVE_CACHE_FIXTURE": str(profile / "cached-mail.sqlite"),
                            "MORROW_NATIVE_CACHE_EXPECTED": str(root / "renderer/thread-expected.js")},
                       check=True, timeout=90)
        index = root / "renderer/index.html"
        html = index.read_text(encoding="utf-8")
        assert html.count("</body>") == 1
        index.write_text(html.replace("</body>", f'<script src="./thread-expected.js"></script>\n<script src="./{script}"></script>\n</body>'),
                         encoding="utf-8")
        print("Check the cache result in the native window, then close it.", flush=True)
        subprocess.run([binary, root, "--dev-profile", profile], check=True, timeout=120)
        assert fingerprint(profile) == before, "Cached-mail SQLite bytes or sidecars changed"
        print(f"Cached-mail SQLite SHA-256 unchanged ({before}) and no sidecars created.")


if __name__ == "__main__":
    main()
