"""Exercise the Templates renderer in the native host with a disposable SQLite store."""

from contextlib import closing
import hashlib
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile


def seed(profile):
    (profile / "settings.json").write_text('{"theme":"dark"}', encoding="utf-8")
    database = profile / "templates.sqlite"
    with closing(sqlite3.connect(database)) as db, db:
        db.executescript("""
            CREATE TABLE accounts (id TEXT PRIMARY KEY);
            INSERT INTO accounts VALUES ('populated'), ('empty');
            CREATE TABLE mail_templates (
                account_id TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL,
                subject TEXT NOT NULL, html_body TEXT NOT NULL, PRIMARY KEY (account_id, id)
            );
        """)
        db.executemany("INSERT INTO mail_templates VALUES (?, ?, ?, ?, ?)", [
            ("populated", "zulu", "Weekly follow-up", "Weekly", "<p>Reminder</p>"),
            ("populated", "b", "brief", "Second", "<p>Second</p>"),
            ("populated", "a", "Brief", "核對資料 📬", "<p><strong>攞齊 &amp; 核對</strong></p>"),
            ("foreign", "a", "Other account", "Private", "<p>Other account</p>"),
        ])
    return database


def fingerprint(profile):
    database = profile / "templates.sqlite"
    assert sorted(path.name for path in profile.iterdir()) == ["settings.json", database.name]
    return hashlib.sha256(database.read_bytes()).hexdigest()


def main():
    if len(sys.argv) != 2:
        raise SystemExit("Usage: check-native-template-snapshot.py NATIVE_LAUNCHER")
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
        script = "check-native-template-snapshot-renderer.js"
        shutil.copyfile(source / "scripts" / script, root / "renderer" / script)
        index = root / "renderer/index.html"
        html = index.read_text(encoding="utf-8")
        assert html.count("</body>") == 1
        index.write_text(html.replace("</body>", f'<script src="./{script}"></script>\n</body>'),
                         encoding="utf-8")
        print("Check the Templates result in the native window, then close it.", flush=True)
        subprocess.run([binary, root, "--dev-profile", profile], check=True, timeout=120)
        assert fingerprint(profile) == before, "Templates SQLite bytes or sidecars changed"
        print("Templates SQLite SHA-256 unchanged and no sidecars created.")


if __name__ == "__main__":
    main()
