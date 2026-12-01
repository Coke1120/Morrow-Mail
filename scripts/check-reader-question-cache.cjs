"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

test("Reader questions require the current connected mailbox and read only its cached body", async () => {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "reader-question-cache-"));
  Object.assign(process.env, { MORROW_USER_DATA: profile, MORROW_MAIL_DIR: profile, MORROW_AI_CONFIG_DIR: profile,
    MORROW_MAIL_SECRETS: "memory" });
  const db = require("../host/mail/db");
  const engine = require("../host/mail/engine");
  try {
    await engine.init();
    const id = "office";
    db.insertAccount({ id, email: "office@example.invalid", username: "office@example.invalid", profile: "custom",
      imapHost: "imap.example.invalid", imapPort: 993, imapTls: true, smtpHost: "smtp.example.invalid", smtpPort: 465, smtpTls: true, createdAt: 1 });
    db.replaceFolders(id, [{ path: "INBOX", name: "Inbox", wellKnown: "inbox" }], "/");
    db.insertMessage({ id: "invoice", accountId: id, folderPath: "INBOX", uid: 1, uidValidity: 1, unread: true,
      rfcMessageId: "<invoice@example.invalid>", subject: "Invoice", date: "2026-12-01T00:00:00Z",
      listSortTs: 1, textBody: "Payment is due Friday.", bodyComplete: true });
    const source = { accountId: id, emailId: "invoice", bodyEpoch: 0 };
    const snapshot = engine.readerQuestionMessage(source);
    assert.equal(snapshot.textBody, "Payment is due Friday.");
    assert.equal(snapshot.bodyComplete, true);
    assert.throws(() => engine.readerQuestionMessage({ ...source, emailId: "missing" }));
    assert.throws(() => engine.readerQuestionMessage({ ...source, accountId: "other" }));
    assert.throws(() => engine.readerQuestionMessage({ ...source, bodyEpoch: 1 }));
    db.setAuthError(id, "Synthetic reconnection required");
    assert.throws(() => engine.readerQuestionMessage(source));
    assert.equal(db.messageById("invoice").unread, 1);
  } finally {
    await db.close();
    fs.rmSync(profile, { recursive: true, force: true });
  }
});
