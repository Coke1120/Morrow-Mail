"use strict";

const assert = require("node:assert/strict");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const profilePrefix = "morrow-native-writer-handoff-";
const smoke = require("./run-electron-mail-smoke.cjs");
if (!process.versions.electron) {
  process.env.MORROW_SYNTHETIC_RUST = fs.realpathSync(process.argv[2]);
  smoke(__filename, profilePrefix);
  return;
}

const profile = smoke.fixturePath(profilePrefix);
const { app } = require("electron");
app.setPath("userData", profile);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
const db = require("../host/mail/db");
const { handoff } = require("../host/mail/synthetic-handoff");
const { account } = require("./mail-performance-fixture");

function fingerprint() {
  return fs.readdirSync(profile)
    .filter(name => name.startsWith("mail.sqlite"))
    .sort()
    .map(name => [name, createHash("sha256").update(fs.readFileSync(path.join(profile, name))).digest("hex")]);
}

async function run() {
  const launcher = process.env.MORROW_SYNTHETIC_RUST;
  const resources = path.join(profile, "rust-ui");
  const source = path.resolve(__dirname, "..");
  for (const relative of ["renderer", "shared", "resources", "rust/desktop-fixture", "rust/desktop-macos/src", "rust/desktop-windows/src"]) {
    fs.cpSync(path.join(source, relative), path.join(resources, relative), { recursive: true });
  }
  fs.copyFileSync(path.join(__dirname, "check-native-writer-handoff-renderer.js"),
    path.join(resources, "rust/desktop-fixture/smoke.js"));
  await db.open(path.join(profile, "mail.sqlite"));
  try {
    for (const id of ["selected", "other"]) {
      db.insertAccount({ ...account, id, email: id + "@example.invalid" });
      db.replaceFolders(id, [
        { path: "INBOX", name: "Inbox", wellKnown: "inbox" },
        { path: "Archive", name: "Archive", wellKnown: "archive" },
      ]);
    }
    const insert = (id, accountId, folderPath, textBody) => db.insertMessage({
      id, accountId, folderPath, subject: id, from: "sender@example.invalid",
      date: "2026-01-01T00:00:00Z", listSortTs: 1767225600000, bodyComplete: true, textBody,
    });
    insert("committed", "selected", "INBOX", "Committed writer body — 收件匣 🌱");
    insert("other-folder", "selected", "Archive", "Outside folder");
    insert("other-account", "other", "INBOX", "Outside account");
    const options = { launcher, resources, accountId: "selected", folderPath: "INBOX", smoke: true };
    assert.throws(() => handoff({ ...options, folderPath: "Archive" }), /synthetic Inbox/);
    const controller = new AbortController();
    const original = fingerprint();
    const cancelled = handoff({ ...options, signal: controller.signal });
    controller.abort();
    await assert.rejects(cancelled, { name: "AbortError" });
    assert.deepEqual(fingerprint(), original, "Cancellation changed the source");
    const transfer = handoff(options);
    insert("later", "selected", "INBOX", "Committed after capture");
    const afterInsert = fingerprint();
    await transfer;
    assert.deepEqual(fingerprint(), afterInsert, "Transfer changed the source");
    assert.equal(db.messageById("later").text_body, "Committed after capture");
    console.log("Live Electron writer: cancel, retry, later commit, source SHA-256 and normal Rust exit passed");
  } finally {
    await db.close();
  }
}
app.whenReady().then(run).then(() => app.exit(), error => {
  console.error(error);
  app.exit(1);
});
