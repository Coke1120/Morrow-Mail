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
const childProcess = require("node:child_process");
const { spawn } = childProcess;
const root = path.resolve(__dirname, "..");
let stallNext = false;
let stalled;
let closed;
childProcess.spawn = (launcher, args, options) => {
  assert.equal(args[0], root);
  assert.equal(options.cwd, root);
  assert.deepEqual(Object.keys(options.env).sort(), process.platform === "win32" ? ["SystemRoot", "TEMP"] : ["TMPDIR"]);
  assert.ok(!Object.values(options.env).includes(profile));
  const child = spawn(launcher, args, options);
  if (stallNext) {
    stallNext = false;
    // Withhold the frame from the real launcher so it stays blocked reading stdin.
    child.stdin.cork();
    stalled = child;
    closed = false;
    child.once("close", () => { closed = true; });
  }
  return child;
};
const { handoff } = require("../host/mail/synthetic-handoff");
childProcess.spawn = spawn;
const { account } = require("./mail-performance-fixture");

function fingerprint() {
  return fs.readdirSync(profile)
    .filter(name => name.startsWith("mail.sqlite"))
    .sort()
    .map(name => [name, createHash("sha256").update(fs.readFileSync(path.join(profile, name))).digest("hex")]);
}

async function run() {
  const launcher = process.env.MORROW_SYNTHETIC_RUST;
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
    const options = { launcher, accountId: "selected", folderPath: "INBOX", smoke: true };
    assert.throws(() => handoff({ ...options, folderPath: "Archive" }), /synthetic Inbox/);
    const controller = new AbortController();
    const original = fingerprint();
    stallNext = true;
    const cancelled = handoff({ ...options, signal: controller.signal });
    await new Promise(resolve => stalled.once("spawn", resolve));
    controller.abort();
    await assert.rejects(cancelled, { name: "AbortError" });
    assert.ok(closed && stalled.killed, "Cancelled launcher must be terminated and reaped");
    assert.deepEqual(fingerprint(), original, "Cancellation changed the source");
    stallNext = true;
    await assert.rejects(handoff(options), /timed out before commit/);
    assert.ok(closed && stalled.killed, "Timed-out launcher must be terminated and reaped");
    assert.deepEqual(fingerprint(), original, "Timeout changed the source");
    const transfer = handoff(options);
    insert("later", "selected", "INBOX", "Committed after capture");
    const afterInsert = fingerprint();
    await transfer;
    assert.deepEqual(fingerprint(), afterInsert, "Transfer changed the source");
    assert.equal(db.messageById("later").text_body, "Committed after capture");
    console.log("Live Electron writer: stalled cancel, timeout, retry, later commit, source SHA-256 and normal Rust exit passed");
  } finally {
    await db.close();
  }
}
app.whenReady().then(run).then(() => app.exit(), error => {
  console.error(error);
  app.exit(1);
});
