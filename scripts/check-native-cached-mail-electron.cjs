"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const prefix = "morrow-native-cache-electron-";
const smoke = require("./run-electron-mail-smoke.cjs");
if (!process.versions.electron) {
  smoke(__filename, prefix);
  return;
}

const temp = smoke.fixturePath(prefix);
const { app } = require("electron");
const { account } = require("./mail-performance-fixture");
Object.assign(process.env, { MORROW_MAIL_DIR: temp, MORROW_USER_DATA: temp,
  MORROW_AI_CONFIG_DIR: temp, MORROW_MAIL_SECRETS: "memory" });
delete process.env.MORROW_CACHED_MAIL_THREAD_RUST;
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const engine = require("../host/mail/engine");
const db = require("../host/mail/db");
const remote = require("../host/mail/remote");
global.fetch = remote.withClient = async () => assert.fail("Unexpected provider request");

async function run() {
  const source = new (require("better-sqlite3"))(process.env.MORROW_NATIVE_CACHE_FIXTURE,
    { readonly: true, fileMustExist: true });
  const accountId = "populated";
  const folders = ["fixture-inbox", "fixture-archive"];
  try {
    await engine.init();
    db.insertAccount({ ...account, id: accountId });
    db.replaceFolders(accountId, folders.map((folder, index) => ({
      path: folder, name: folder, wellKnown: index ? "archive" : "inbox",
    })));
    const rows = source.prepare(`SELECT * FROM messages WHERE account_id COLLATE BINARY = ?
      AND folder_path COLLATE BINARY IN (?, ?) ORDER BY rowid`).all(accountId, ...folders);
    for (const [index, row] of rows.entries()) {
      db.insertMessage({ id: row.id, accountId, folderPath: row.folder_path, uid: index + 1,
        threadId: row.thread_id, subject: row.subject, snippet: row.snippet, from: row.from_addr,
        fromDisplayName: row.from_display_name,
        date: row.date_iso, listSortTs: row.list_sort_ts, unread: !!row.unread,
        bodyComplete: !!row.has_body, textBody: row.text_body });
      if (row.gmail_id) db.updateMessage(row.id, { gmail_id: row.gmail_id });
    }
    const cases = [];
    const channel = "mail:listThreadMessages";
    for (const params of [
      { accountId, threadId: "inbox-message", emailId: "inbox-message", headersOnly: true },
      { accountId, threadId: "inbox-message", emailId: "b" },
      { accountId, threadId: "absent" },
      { accountId, threadId: "Inbox-Message" },
      { accountId },
    ]) {
      const reply = await engine.answer(channel, [params]);
      assert.equal(reply.success, true);
      cases.push({ channel, params, reply });
    }
    assert.deepEqual(cases[0].reply.data.map(row => row.id), ["b", "inbox-message"]);
    assert.ok(!("textBody" in cases[0].reply.data[0]));
    assert.equal(cases[1].reply.data[1].textBody, "Inbox body — 收件匣 🌱");
    assert.deepEqual(cases[1].reply.data.map(({ id, from, fromAddress }) => ({ id, from, fromAddress })), [
      { id: "b", from: "Sales desk", fromAddress: "" },
      { id: "inbox-message", from: "Alice Chan <ALICE@example.test>", fromAddress: "alice@example.test" },
    ]);
    const senderCases = [];
    for (const options of [
      {},
      { sortDirection: "desc" },
      { limit: 1, offset: 1 },
      { folderId: folders[0] },
    ]) {
      const params = { accountId, folderId: folders[1], cacheOnly: true,
        sortBy: "sender", sortDirection: "asc", ...options };
      const reply = await engine.answer("mail:listFromCache", [params]);
      assert.equal(reply.success, true);
      const { emails, total, geometry, hasMoreInCache } = reply.data;
      senderCases.push({ params, ids: emails.map(row => row.id), total, geometry, hasMoreInCache });
    }
    assert.deepEqual(senderCases.map(test => test.ids), [["a", "c", "b"], ["b", "c", "a"], ["c"], ["inbox-message"]]);
    fs.copyFileSync(path.join(path.dirname(process.env.MORROW_NATIVE_CACHE_FIXTURE), "settings.json"),
      path.join(temp, "settings.json"));
    const dateChannel = "morrow:configGetDateFormat";
    const timeChannel = "morrow:configGetTimeFormat";
    const layoutChannel = "morrow:configGetMailView";
    const settings = require("../host/settings");
    const dateFormat = settings.answer(dateChannel);
    const timeFormat = settings.answer(timeChannel);
    assert.equal(dateFormat, "dd/mm/yyyy");
    const expectedTime = process.env.MORROW_NATIVE_CACHE_TIME_FORMAT;
    assert.equal(timeFormat, expectedTime && expectedTime !== "default" ? expectedTime : "system");
    cases.push({ channel: dateChannel, reply: dateFormat }, { channel: timeChannel, reply: timeFormat });
    cases.push({ channel: layoutChannel, reply: settings.answer(layoutChannel) });
    const compactChannel = "morrow:configGetCompactMessageList";
    cases.push({ channel: compactChannel, reply: settings.answer(compactChannel) });
    const chipsChannel = "morrow:configGetShowFolderChips";
    cases.push({ channel: chipsChannel, reply: settings.answer(chipsChannel) });
    const hiddenChannel = "morrow:configGetMailHiddenColumns";
    const hiddenColumns = settings.answer(hiddenChannel);
    assert.deepEqual(hiddenColumns, process.env.MORROW_NATIVE_CACHE_HIDDEN_COLUMNS === "hidden" ? ["sender", "location"] : []);
    cases.push({ channel: hiddenChannel, reply: hiddenColumns });
    const conversation = process.env.MORROW_NATIVE_CACHE_CONVERSATION || "default";
    fs.writeFileSync(path.resolve(process.env.MORROW_NATIVE_CACHE_EXPECTED),
      `const nativeCacheElectronCases = ${JSON.stringify(cases)};\nconst nativeCacheConversation = ${JSON.stringify(conversation)};\n` +
      `const nativeCacheSenderCases = ${JSON.stringify(senderCases)};\n` +
      `const nativeCacheInboxDate = ${JSON.stringify(rows.find(row => row.id === "inbox-message").date_iso)};\n`);
    console.log(`Electron generated cached conversation replies, Sender pages and saved time format ${timeFormat}`);
  } finally {
    source.close();
    await db.close();
  }
}

app.whenReady().then(run).then(() => app.exit(), error => {
  console.error(error);
  app.exit(1);
});
