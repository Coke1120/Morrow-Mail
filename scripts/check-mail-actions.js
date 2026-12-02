const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

async function run() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-mail-actions-"));
  const env = { MORROW_MAIL_DIR: process.env.MORROW_MAIL_DIR, MORROW_MAIL_SECRETS: process.env.MORROW_MAIL_SECRETS };
  process.env.MORROW_MAIL_DIR = dir;
  process.env.MORROW_MAIL_SECRETS = "memory";
  const engine = require("../host/mail/engine");
  const db = require("../host/mail/db");
  const secrets = require("../host/mail/secrets");
  const remote = require("../host/mail/remote");
  const saved = { withClient: remote.withClient, changeFlags: remote.changeFlags, moveUid: remote.moveUid };
  const flagCalls = [];
  try {
    await engine.init();
    db.insertAccount({
      id: "act", email: "act@example.invalid", username: "act", profile: "custom", createdAt: Date.now(),
      imapHost: "imap.example.invalid", imapPort: 993, imapTls: true,
      smtpHost: "smtp.example.invalid", smtpPort: 587, smtpTls: true,
    });
    secrets.setPassword("act", "fixture-only");
    db.replaceFolders("act", [{ path: "INBOX", name: "Inbox", wellKnown: "inbox" }]);
    db.insertMessage({
      id: "act-1", accountId: "act", folderPath: "INBOX", uid: 4, uidValidity: 1,
      date: new Date().toISOString(), listSortTs: Date.now(), unread: true,
    });
    remote.withClient = async () => { throw new Error("connection refused before STORE"); };
    remote.changeFlags = async () => { flagCalls.push("flags"); };
    const optimistic = await engine.answer("mail:toggleStar", [{ emailId: "act-1", isStarred: true }]);
    assert.equal(optimistic.success, true);
    assert.equal(db.messageById("act-1").starred, 1);
    assert.equal(flagCalls.length, 0);
    const rolled = await engine.settleActions();
    assert.equal(rolled.outcomes.find((row) => row.id === "act-1").status, "failed");
    assert.equal(db.messageById("act-1").starred, 0);
    assert.equal(flagCalls.length, 0);

    remote.withClient = async (_account, _secret, work) => work({});
    remote.changeFlags = async () => { flagCalls.push("flags"); throw new Error("flag rejected"); };
    const kept = await engine.answer("mail:toggleStar", [{ emailId: "act-1", isStarred: true }]);
    assert.equal(kept.success, true);
    assert.equal(db.messageById("act-1").starred, 1);
    const uncertain = await engine.settleActions();
    const outcome = uncertain.outcomes.find((row) => row.id === "act-1");
    assert.equal(outcome.status, "unknown");
    assert.match(outcome.error, /flag rejected/);
    assert.match(outcome.error, /star stays on this device/);
    assert.equal(db.messageById("act-1").starred, 1);
    assert.equal(flagCalls.length, 1);

    db.insertMessage({
      id: "act-local", accountId: "act", folderPath: "INBOX", uid: 0, uidValidity: 0,
      date: new Date().toISOString(), listSortTs: Date.now(), unread: true,
    });
    db.replaceFolders("act", [
      { path: "INBOX", name: "Inbox", wellKnown: "inbox" },
      { path: "Archive", name: "Archive", wellKnown: "archive" },
      { path: "Trash", name: "Trash", wellKnown: "deleteditems" },
    ]);
    for (const [channel, params] of [
      ["mail:delete", {emailId:"act-local", accountId:"other"}],
      ["mail:threadTrash", {emailId:"act-local", accountId:"other", threadId:"missing"}],
      ["mail:deleteBatch", {items:[{emailId:"act-local", accountId:"act"}, {emailId:"act-1", accountId:"other"}]}],
    ]) {
      const before = db.mailActionsForMessage("act-local").length;
      const denied = await engine.answer(channel, [params]);
      assert.equal(denied.success, false, channel + " must reject the wrong mailbox");
      assert.equal(db.messageById("act-local").folder_path, "INBOX");
      assert.equal(db.mailActionsForMessage("act-local").length, before, "no partial batch acceptance");
    }
    // Simulate a message entering Trash after the row menu/confirmation opened.
    db.insertMessage({ id: "act-trash", accountId: "act", folderPath: "Trash", uid: 0, uidValidity: 0,
      date: new Date().toISOString(), listSortTs: Date.now(), unread: true });
    for (const [channel, params] of [
      ["mail:delete", { emailId: "act-trash", accountId: "act", moveToTrashOnly: true }],
      ["mail:deleteBatch", { folderWellKnownName: "trash", moveToTrashOnly: true,
        items: [{emailId:"act-local",accountId:"act"}, {emailId:"act-trash",accountId:"act"}] }],
    ]) {
      const before = db.mailActionsForMessage("act-local").length;
      const denied = await engine.answer(channel, [params]);
      assert.equal(denied.success, false, "Move to Trash must reject an already-Trash source");
      assert.equal(denied.error.code, "already-trash");
      assert.equal(db.mailActionsForMessage("act-local").length, before, "no partial batch acceptance");
      assert.equal(db.mailActionsForMessage("act-trash").length, 0, "no permanent or same-folder move");
      assert.equal(db.messageById("act-local").folder_path, "INBOX");
      assert.equal(db.messageById("act-trash").folder_path, "Trash");
    }
    const trashed = await engine.answer("mail:deleteBatch", [{ items:[{emailId:"act-local",accountId:"act"}], folderWellKnownName:"trash", moveToTrashOnly:true }]);
    assert.equal(trashed.success, true);
    assert.equal(db.messageById("act-local").folder_path, "Trash", "a stale Trash hint cannot choose permanent deletion");
    assert.equal(JSON.parse(db.mailActionsForMessage("act-local").at(-1).intent_json).permanent, false);
    await engine.answer("mail:undoRemoval", [{ opIds: trashed.data.opIds }]);
    assert.equal(db.messageById("act-local").folder_path, "INBOX");
    const moved = await engine.answer("mail:archive", [{ emailId: "act-local", accountId: "act" }]);
    assert.equal(moved.success, true);
    assert.equal(moved.data.opIds.length, 1);
    assert.equal(db.messageById("act-local").folder_path, "Archive");
    assert.equal(flagCalls.length, 1);
    const restored = await engine.answer("mail:undoRemoval", [{ opIds: moved.data.opIds }]);
    assert.equal(restored.success, true);
    assert.equal(db.messageById("act-local").folder_path, "INBOX");
    const replay = await engine.answer("mail:undoRemoval", [{ opIds: moved.data.opIds }]);
    assert.equal(replay.data.outcomes[0].status, "failed");
    assert.equal(db.messageById("act-local").folder_path, "INBOX");

    for (const [id, status] of [["file-verified", "completed"], ["file-unconfirmed", "unknown"]]) {
      db.insertMessage({ id, accountId: "act", folderPath: "INBOX", uid: id === "file-verified" ? 11 : 12,
        uidValidity: 1, date: new Date().toISOString(), listSortTs: Date.now(), unread: true });
      remote.moveUid = async (_client, source, _uid, destination) => {
        assert.deepEqual([source, destination], ["INBOX", "Archive"]);
        if (status === "unknown") throw new Error("connection lost after MOVE");
        return { uid: 21, uidValidity: 2 };
      };
      const requested = await engine.answer("mail:moveToFolder", [
        { emailId: id, accountId: "act", targetFolderId: "Archive", rememberMoveDestination: true },
      ]);
      assert.equal(requested.success, true);
      assert.equal(requested.data.pending[0].moveDestination, undefined);
      const settled = (await engine.settleActions()).outcomes.find(outcome => outcome.id === id);
      assert.equal(settled.status, status);
      assert.deepEqual(settled.moveDestination, status === "completed" ? { accountId: "act", id: "Archive" } : undefined);
    }
  } finally {
    await engine.settleActions().catch(() => {});
    Object.assign(remote, saved);
    secrets.deletePassword("act");
    db.close();
    for (const [key, value] of Object.entries(env)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    fs.rmSync(dir, { recursive: true, force: true });
  }
  console.log("mail-actions-ok");
}

module.exports = { run };

if (require.main === module) {
  run().then(() => process.exit(0)).catch((error) => {
    console.error(error);
    process.exit(1);
  });
}
