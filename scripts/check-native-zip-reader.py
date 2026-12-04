"""Run the actual native Reader with a disposable ZIP attachment snapshot."""

from contextlib import closing
import hashlib
import io
import json
from pathlib import Path
import shutil
import sqlite3
import struct
import subprocess
import sys
import tempfile
import zipfile
import zlib


def catalog():
    # Same synthetic catalog.zip as the installed Electron acceptance run 47406361249.
    name = b"docs/contacts.csv"
    path = struct.pack("<BI", 1, zlib.crc32(name)) + "docs/聯絡表.csv".encode()
    entry = zipfile.ZipInfo(name.decode())
    entry.extra = struct.pack("<HH", 0x7075, len(path)) + path
    output = io.BytesIO()
    with zipfile.ZipFile(output, "w") as archive:
        archive.writestr(entry, b"data")
    return output.getvalue()


def seed(profile):
    (profile / "settings.json").write_text('{"theme":"light"}', encoding="utf-8")
    raw = catalog()
    central = struct.unpack_from("<I", raw, len(raw) - 6)[0]
    encrypted = bytearray(raw)
    encrypted[central + 8] |= 1
    entry_limit = bytearray(raw)
    struct.pack_into("<HH", entry_limit, len(raw) - 14, 251, 251)
    with closing(sqlite3.connect(profile / "cached-mail.sqlite")) as db, db:
        db.executescript("""
            CREATE TABLE messages (id TEXT, account_id TEXT COLLATE NOCASE, folder_path TEXT,
                subject TEXT, from_addr TEXT, date_iso TEXT, list_sort_ts INTEGER,
                unread INTEGER, has_body INTEGER, text_body TEXT);
            CREATE TABLE zip_attachments (account_id TEXT COLLATE NOCASE, email_id TEXT COLLATE NOCASE,
                attachment_id TEXT COLLATE NOCASE, filename TEXT COLLATE NOCASE, data BLOB);
        """)
        db.executemany("""INSERT INTO messages VALUES (?, ?, 'fixture-inbox',
            'Synthetic ZIP Reader', 'sender@example.test', '2026-01-01T00:00:00Z', 1767225600000,
            0, 1, 'Synthetic attachment only.')""", [
                ("catalog-message", "populated"), ("other-message", "populated"),
                ("catalog-message", "Populated"),
            ])
        db.executemany("INSERT INTO zip_attachments VALUES (?, ?, ?, ?, ?)", [
            ("populated", "catalog-message", "catalog", "catalog.zip", raw),
            ("populated", "catalog-message", "broken", "broken.zip", raw[:-1]),
            ("populated", "catalog-message", "encrypted", "encrypted.zip", bytes(encrypted)),
            ("populated", "catalog-message", "entry-limit", "entry-limit.zip", bytes(entry_limit)),
            ("populated", "other-message", "foreign-message", "foreign.zip", raw),
            ("Populated", "catalog-message", "foreign-account", "foreign.zip", raw),
        ])


def fingerprint(profile):
    assert sorted(path.name for path in profile.iterdir()) == ["cached-mail.sqlite", "settings.json"]
    return {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in profile.iterdir()}


def main():
    if len(sys.argv) not in (2, 3):
        raise SystemExit("Usage: check-native-zip-reader.py NATIVE_LAUNCHER [RUST_TEMP_DIRECTORY]")
    binary = Path(sys.argv[1]).resolve(strict=True)
    source = Path(__file__).resolve().parents[1]
    temp = sys.argv[2] if len(sys.argv) == 3 else None
    with tempfile.TemporaryDirectory(prefix="morrow-dev-profile-", dir=temp) as directory, \
            tempfile.TemporaryDirectory(prefix="morrow-zip-reader-", dir=temp) as staging:
        profile, root = Path(directory), Path(staging)
        seed(profile)
        before = fingerprint(profile)
        for folder in ("renderer", "shared", "resources", "rust/desktop-fixture",
                       "rust/desktop-macos/src", "rust/desktop-windows/src"):
            shutil.copytree(source / folder, root / folder)
        script = "check-native-zip-reader.js"
        shutil.copyfile(source / "scripts" / script, root / "renderer" / script)
        index = root / "renderer/index.html"
        html = index.read_text(encoding="utf-8")
        assert html.count("</body>") == 1
        index.write_text(html.replace("</body>", f'<script src="./{script}"></script>\n</body>'),
                         encoding="utf-8")
        print("Wait for 'ZIP Reader PASS' in the Reader title, then close the native windows.", flush=True)
        subprocess.run([binary, root, "--dev-profile", profile], check=True, timeout=100)
        assert fingerprint(profile) == before, "Fixture files changed or sidecars were created"
        print(f"SHA-256 unchanged and no files added: {json.dumps(before, sort_keys=True)}", flush=True)


if __name__ == "__main__":
    main()
