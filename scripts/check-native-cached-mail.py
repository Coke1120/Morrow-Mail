"""Launch the unchanged native mail list with a disposable SQLite fixture."""

from contextlib import closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile


def seed(profile, conversation="default", time_format="default", reading_layout="default",
         compact_list="default", folder_chips="default", hidden_columns="default"):
    settings = {"theme": "dark", "snooze": True, "dateFormat": " dd/mm/yyyy "}
    if time_format != "default":
        settings["timeFormat"] = f" {time_format} "
    if reading_layout != "default":
        settings["mailView"] = {
            "right": {"layout": "right", "listHeight": 200},
            "bottom": {"layout": "bottom", "listHeight": 440.0},
            "window": {"layout": "window", "listHeight": 1600},
            "invalid": {"layout": "bottom", "listHeight": 320.5},
        }[reading_layout]
    if conversation != "default":
        settings["conversationView"] = {"true": True, "false": False}[conversation]
    if compact_list != "default":
        settings["compactMessageList"] = {"true": True, "false": False, "invalid": "false"}[compact_list]
    if folder_chips != "default":
        settings["showFolderChips"] = {"true": True, "false": False, "invalid": "false"}[folder_chips]
    if hidden_columns != "default":
        settings["mailHiddenColumns"] = {
            "hidden": ["location", "subject", "sender", "sender", "unknown", "Date", " recipient ", ["star"], 1, None],
            "invalid": "sender",
        }[hidden_columns]
    (profile / "settings.json").write_text(json.dumps(settings), encoding="utf-8")
    # The mail list shows a clock time for today's messages.
    inbox_time = datetime.now().replace(hour=13, minute=37, second=0, microsecond=0).astimezone(timezone.utc)
    inbox_date = inbox_time.isoformat().replace("+00:00", "Z")
    with closing(sqlite3.connect(profile / "cached-mail.sqlite")) as db, db:
        db.execute("""CREATE TABLE messages (
            id TEXT PRIMARY KEY, account_id TEXT COLLATE NOCASE, folder_path TEXT COLLATE NOCASE,
            subject TEXT, from_addr TEXT, date_iso TEXT, list_sort_ts INTEGER,
            unread INTEGER, has_body INTEGER, text_body TEXT, from_display_name TEXT
        )""")
        db.executemany("INSERT INTO messages VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", [
            (message_id, account, folder, subject,
             {"b": "Sales desk", "inbox-message": "Alice Chan <ALICE@example.test>"}.get(message_id, "sender@example.test"),
             date, stamp, unread, 1,
             {"a": "First archived body — 歸檔 📬", "b": "Earlier filed body — 次序 📬", "c": "Latest archived body — 最近",
              "inbox-message": "Inbox body — 收件匣 🌱"}.get(message_id, "Hidden body"),
             {"a": "alpha", "b": "", "c": "ALPHA"}.get(message_id))
            for message_id, account, folder, subject, date, stamp, unread in [
                ("a", "populated", "fixture-archive", "First", "2026-01-01T00:00:00Z", 1767225600000, 0),
                ("b", "populated", "fixture-archive", "次序 📬", "2026-01-02T00:00:00Z", 1767312000000, 1),
                ("c", "populated", "fixture-archive", "Latest", "2026-01-02T00:00:00Z", 1767312000000, 0),
                ("inbox-message", "populated", "fixture-inbox", "收件匣 🌱", inbox_date, int(inbox_time.timestamp() * 1000), 0),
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
    conversation = sys.argv[2] if len(sys.argv) >= 3 else "default"
    time_format = sys.argv[3] if len(sys.argv) >= 4 else "default"
    reading_layout = sys.argv[4] if len(sys.argv) >= 5 else "default"
    compact_list = sys.argv[5] if len(sys.argv) >= 6 else "default"
    folder_chips = sys.argv[6] if len(sys.argv) >= 7 else "default"
    hidden_columns = sys.argv[7] if len(sys.argv) >= 8 else "default"
    if (len(sys.argv) not in (2, 3, 4, 5, 6, 7, 8) or conversation not in ("default", "true", "false")
            or time_format not in ("default", "system", "12h", "24h")
            or reading_layout not in ("default", "right", "bottom", "window", "invalid")
            or compact_list not in ("default", "true", "false", "invalid")
            or folder_chips not in ("default", "true", "false", "invalid")
            or hidden_columns not in ("default", "hidden", "invalid")):
        raise SystemExit("Usage: check-native-cached-mail.py NATIVE_LAUNCHER [default|true|false] "
                         "[default|system|12h|24h] [default|right|bottom|window|invalid] "
                         "[default|true|false|invalid] [default|true|false|invalid] [default|hidden|invalid]")
    binary = Path(sys.argv[1]).resolve(strict=True)
    source = Path(__file__).resolve().parents[1]
    with tempfile.TemporaryDirectory(prefix="morrow-dev-profile-") as directory, \
            tempfile.TemporaryDirectory(prefix="morrow-renderer-") as staging:
        profile, root = Path(directory), Path(staging)
        seed(profile, conversation, time_format, reading_layout, compact_list, folder_chips, hidden_columns)
        before = fingerprint(profile)
        settings_before = (profile / "settings.json").read_bytes()
        for folder in ("renderer", "shared", "resources", "rust/desktop-fixture",
                       "rust/desktop-macos/src", "rust/desktop-windows/src"):
            shutil.copytree(source / folder, root / folder)
        script = "check-native-cached-mail-renderer.js"
        shutil.copyfile(source / "scripts" / script, root / "renderer" / script)
        subprocess.run(["node", source / "scripts/check-native-cached-mail-electron.cjs"],
                       env={**os.environ, "MORROW_NATIVE_CACHE_CONVERSATION": conversation,
                            "MORROW_NATIVE_CACHE_TIME_FORMAT": time_format,
                            "MORROW_NATIVE_CACHE_HIDDEN_COLUMNS": hidden_columns,
                            "MORROW_NATIVE_CACHE_FIXTURE": str(profile / "cached-mail.sqlite"),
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
        assert (profile / "settings.json").read_bytes() == settings_before, "Settings changed"
        print(f"Cached-mail SQLite SHA-256 unchanged ({before}) and no sidecars created.")


if __name__ == "__main__":
    main()
