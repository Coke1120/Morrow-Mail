"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { createHash } = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const electronSmoke = require("./run-electron-mail-smoke.cjs");
const prefix = "morrow-dev-profile-search-";
const root = path.resolve(__dirname, "..");

if (!process.versions.electron) {
  assert.equal(process.platform + "/" + process.arch, "darwin/arm64");
  electronSmoke(__filename, prefix);
  return;
}

const profile = electronSmoke.fixturePath(prefix);
const { app, session } = require("electron");
const { account } = require("./mail-performance-fixture");
Object.assign(process.env, { MORROW_MAIL_DIR: profile, MORROW_USER_DATA: profile,
  MORROW_AI_CONFIG_DIR: profile, MORROW_MAIL_SECRETS: "memory" });
delete process.env.MORROW_CACHED_MAIL_PAGE_RUST;
delete process.env.MORROW_CACHED_MAIL_THREAD_RUST;
app.setPath("userData", profile);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const remote = require("../host/mail/remote");
global.fetch = remote.withClient = async () => assert.fail("Unexpected provider request");
const db = require("../host/mail/db");
const engine = require("../host/mail/engine");
const accountId = "selected";
const archive = { accountId, folderId: "Archive" };
const thread = { accountId, threadId: "conversation" };
const cachedBodyChannel = "mail:readCachedBody";
const senderChannel = "mail:searchSender";
const suggestChannel = "mail:suggestRecipients";
const sentRecipients = {
  to: ["First Recipient <first@example.invalid>", "second@example.invalid"],
  cc: ["copy@example.invalid"],
  bcc: ["blind-copy@example.invalid"],
};

function assertSentRecipients({ to, cc, bcc }) {
  assert.deepEqual({ to, cc, bcc }, sentRecipients);
}

function rows(emails) {
  return emails.map(({ id, accountId, folderId, subject, from, date, unread, hasBody }) =>
    ({ id, accountId, folderId, subject, from, date, unread, hasBody }));
}

function page({ emails, total, geometry, hasMoreInCache }) {
  const { total: geometryTotal, aboveTop, pageSize } = geometry;
  return { emails: rows(emails), total, geometry: { total: geometryTotal, aboveTop, pageSize }, hasMoreInCache };
}

function fingerprint() {
  return fs.readdirSync(profile).filter(name => name.startsWith("mail.sqlite")).sort().map(name =>
    [name, createHash("sha256").update(fs.readFileSync(path.join(profile, name))).digest("hex")]);
}

async function baseline() {
  await engine.init();
  try {
    for (const id of [accountId, "other", "excluded"]) {
      db.insertAccount({ ...account, id, email: id + (id === "excluded" ? "@example.test" : "@example.invalid") });
      db.replaceFolders(id, [
        { path: "INBOX", name: "Inbox", wellKnown: "inbox" },
        { path: "Archive", name: "Archive", wellKnown: "archive" },
        { path: "Sent", name: "Sent", wellKnown: "sent" },
        { path: "Drafts", name: "Drafts", wellKnown: "drafts" },
      ]);
    }
    for (const [index, [id, owner, folderPath, subject, textBody]] of [
      ["subject", accountId, "Archive", "東京 Update Café ʕς ΑΣ\u{1171E}Α", "Plain"],
      ["body", accountId, "Archive", "Other", "東京 updates"],
      ["sent", accountId, "Sent", "東京 updates", null],
      ["inbox", accountId, "INBOX", "東京 alone", "Inbox body — 收件匣 🌱"],
      ["other", "other", "Archive", "東京 update", "Other account"],
      ["excluded", "excluded", "Archive", "東京 update", "Nonfixture account"],
    ].entries()) {
      const listSortTs = Date.UTC(2026, 0, index + 1);
      const sender = {
        subject: { from: "Jóseﬁne <old@example.invalid>", fromAddress: "sender@example.invalid", fromDisplayName: "Fixturé Sender" },
        body: { from: "Original <old@example.invalid>", fromDisplayName: "Ignored Name" },
        sent: { from: "SENDER@example.invalid", fromDisplayName: "Sent Sender" },
      }[id] ?? { from: "sender@example.invalid" };
      db.insertMessage({ id, accountId: owner, folderPath, subject, textBody, listSortTs,
        ...sender, ...(id === "sent" ? sentRecipients : {}), htmlBody: id === "sent" ? "<p>Sent body</p>" : null,
        threadId: thread.threadId, date: new Date(listSortTs).toISOString(),
        dateSource: id === "sent" ? "header" : "received",
        uid: index + 1, unread: index % 2 === 0, bodyComplete: id !== "body" });
    }

    // Mimic an older row that only stored the original bare address.
    db.updateMessage("sent", { from_address: null, gmail_id: "copy" });
    db.updateMessage("subject", { gmail_id: "copy" });

    const receivedPdf = { id: "received-pdf", filename: "received.pdf", mimeType: "application/pdf", size: 256 };
    const draftPdf = { id: "draft-pdf", filename: "draft.pdf", mimeType: "application/pdf", size: 512 };
    db.insertMessage({
      id: "draft-with-pdf", accountId, folderPath: "Drafts", subject: "PDF draft",
      from: "sender@example.invalid", fromDisplayName: "Fixture Sender",
      to: ["draft-recipient@example.invalid"], textBody: "Draft body",
      hasAttachments: true, attachments: [{ ...draftPdf, storageUrl: "local:fixture-pdf", cacheKey: "private-draft-key" }],
      isDraft: true, draftPending: true, bodyComplete: true, rfcMessageId: "<draft@example.invalid>",
      date: "2026-01-01T00:00:00.000Z", listSortTs: Date.UTC(2026, 0, 1), dateSource: "header",
    });

    // Extra headers are read on the cached-body path, independent of opening a conversation.
    db.insertMessage({
      id: "sent-headers", accountId, folderPath: "Sent", subject: "Header detail",
      textBody: null, htmlBody: "<p>Sent body</p>", ...sentRecipients, bodyComplete: true, uid: 7,
      date: "2026-01-01T00:00:00.000Z", listSortTs: Date.UTC(2026, 0, 1), dateSource: "header",
      rfcMessageId: "<sent@example.invalid>",
      inReplyTo: "<parent@example.invalid>",
      hasAttachments: true, attachments: [{ ...receivedPdf, storageUrl: "provider:fixture-pdf", cacheKey: "private-received-key" }],
      recipientHeaders: { replyTo: ["reply@example.invalid"],
        followupReply: { kind: "ordinary", receivedAt: 42 }, followupConfirmedRecipient: "private" },
    });

    const cases = [];
    for (const [params, ids, from] of [
      [{ ...archive, cacheOnly: true, limit: 1, offset: 1 }, ["subject"], "Fixturé Sender <sender@example.invalid>"],
      [{ accountId, folderId: "Sent", cacheOnly: true }, ["sent", "sent-headers"], "Sent Sender <sender@example.invalid>"],
    ]) {
      const { success, data } = await engine.answer("mail:listFromCache", [params]);
      assert.equal(success, true);
      const expected = page(data);
      assert.deepEqual(expected.emails.map(row => row.id), ids);
      assert.equal(expected.emails[0].from, from);
      cases.push({ channel: "mail:listFromCache", params, expected, project: "page" });
    }
    for (const [params, ids] of [
      [{ ...archive, query: "東京 UPD" }, ["subject", "body"]],
      [{ accountId, query: "東京 upd" }, ["sent", "subject", "body"]],
      [{ accountId, folderId: "Sent", query: "東京" }, ["sent"]],
      [{ ...archive, query: "update 東京 update", sortBy: "date", sortDirection: "asc", limit: 1 }, ["subject"]],
      [{ ...archive, query: " \t🌱 " }, []],
      [{ ...archive, query: "東京 missing" }, []],
      [{ ...archive, query: "CAFE" }, ["subject"]],
      [{ ...archive, query: "ＣＡＦÉ" }, ["subject"]],
      [{ ...archive, query: "Cafe\u0301" }, ["subject"]],
      [{ ...archive, query: "Ca\u0903fé\uA7CB🅰" }, ["subject"]],
      [{ ...archive, query: "JOSEﬁNE" }, ["subject"]],
      [{ ...archive, query: "ʕΣ ΑΣ\u{1171E}Α" }, ["subject"]],
    ]) {
      const { success, data } = await engine.answer("mail:searchLocal", [params]);
      assert.equal(success, true);
      const expected = rows(data);
      assert.deepEqual(expected.map(row => row.id), ids);
      if (ids.includes("subject")) assert.equal(expected.find(row => row.id === "subject").from, "Fixturé Sender <sender@example.invalid>");
      if (ids.includes("body")) assert.equal(expected.find(row => row.id === "body").from, "Original <old@example.invalid>");
      cases.push({ channel: "mail:searchLocal", params, expected, project: "rows" });
    }
    const globalQuery = { query: "東京 upd" };
    const global = await engine.answer("mail:searchLocal", [globalQuery]);
    assert.equal(global.success, true);
    const expected = rows(global.data.filter(row => row.accountId !== "excluded"));
    assert.deepEqual(expected.map(row => row.id), ["other", "sent", "subject", "body"]);
    cases.push({ channel: "mail:search", params: globalQuery, expected, project: "rows" });
    for (const [params, ids] of [
      [{ ...archive, emailId: "subject", cacheOnly: true }, ["subject", "body", "inbox"]],
      [{ accountId, emailId: "sent", includeThread: true }, ["sent", "body", "inbox"]],
      [{ ...archive, emailId: "body", cacheOnly: true, includeThread: false }, []],
    ]) {
      const { success, data } = await engine.answer("mail:openEmail", [params]);
      assert.equal(success, true);
      assert.equal(data.email.id, params.emailId);
      assert.equal(data.email.hasBody, true);
      assert.equal(data.email.bodyComplete, params.emailId !== "body");
      assert.equal(data.isThread, ids.length > 1);
      assert.deepEqual(data.threadMessages.map(row => row.id), ids);
      assert.ok(data.threadMessages.every(row => !Object.hasOwn(row, "textBody")));
      if (params.emailId === "sent") {
        assertSentRecipients(data.email);
        assertSentRecipients(data.threadMessages[0]);
      }
      cases.push({ channel: "mail:openEmail", params, expected: data });
    }
    for (const headersOnly of [true, false]) {
      const params = { ...thread, emailId: "sent", headersOnly };
      const { success, data } = await engine.answer("mail:listThreadMessages", [params]);
      assert.equal(success, true);
      assert.deepEqual(data.map(row => [row.id, row.folderId, row.from]), [
        ["sent", "Sent", "Sent Sender <sender@example.invalid>"],
        ["body", "Archive", "Original <old@example.invalid>"],
        ["inbox", "INBOX", "sender@example.invalid"],
      ]);
      assert.deepEqual(data.map(row => [row.hasBody, row.bodyComplete]), [[true, true], [true, false], [true, true]]);
      assert.ok(data.every(row => Object.hasOwn(row, "textBody") === !headersOnly));
      assertSentRecipients(data[0]);
      cases.push({ channel: "mail:listThreadMessages", params, expected: data });
    }
    for (const [emailId, folderId, textBody, htmlBody] of [
      ["inbox", "INBOX", "Inbox body — 收件匣 🌱", null],
      ["subject", "Archive", "Plain", null],
      ["body", "Archive", "東京 updates", null],
      ["sent", "Sent", null, "<p>Sent body</p>"],
      ["sent-headers", "Sent", null, "<p>Sent body</p>"],
      ["draft-with-pdf", "Drafts", "Draft body", null],
    ]) {
      const params = { accountId, emailId, bodyEpoch: 0 };
      const expected = await engine.answer(cachedBodyChannel, [params]);
      assert.equal(expected.success, true);
      const { email } = expected.data;
      assert.deepEqual([email.id, email.folderId, email.textBody, email.htmlBody], [emailId, folderId, textBody, htmlBody]);
      assert.equal(email.bodyWarning, "");
      if (folderId === "Sent") assertSentRecipients(email);
      if (emailId === "sent-headers") {
        assert.deepEqual(email.headerTimes, { sent: email.date, received: 42 });
        assert.equal(email.messageId, "<sent@example.invalid>");
        assert.equal(email.inReplyTo, "<parent@example.invalid>");
        assert.deepEqual(email.recipientHeaders, { replyTo: ["reply@example.invalid"] });
        assert.deepEqual(email.replyTo, ["reply@example.invalid"]);
        assert.equal(email.hasAttachments, true);
        assert.deepEqual(email.attachments, [{ ...receivedPdf, contentId: null, isInlineFromApi: false }]);
      }
      if (emailId === "draft-with-pdf") {
        assert.equal(email.isDraft, true);
        assert.equal(email.draftPending, true);
        assert.equal(email.fromDisplayName, "Fixture Sender");
        assert.match(email.draftRevision, /^[a-f0-9]{64}$/);
        assert.equal(email.draftRevision, db.draftRevision(db.messageById(emailId)));
        assert.equal(email.hasAttachments, true);
        assert.deepEqual(email.attachments, [{
          ...draftPdf, contentId: null, isInlineFromApi: false, storageUrl: "local:fixture-pdf",
        }]);
      }
      cases.push({ channel: cachedBodyChannel, params, expected, project: "envelope" });
    }
    for (const [params, code, message] of [
      ...[{ accountId: "other", emailId: "sent" }, { accountId: "missing", emailId: "sent" },
        { emailId: "sent" }, { accountId }, { accountId, emailId: "missing", bodyEpoch: 0 }, null]
        .map(params => [params, "email-gone", "That message is no longer in this mailbox."]),
      ...[undefined, "0", 0.5, 1].map(bodyEpoch => [{ accountId, emailId: "sent", bodyEpoch },
        "message_changed", "The mailbox connection changed. Reopen the message."]),
      [{ accountId, emailId: "sent", bodyEpoch: 0, contextOwners: [] },
        "invalid_context", "This reviewed message action is invalid. Close it and review the messages again."],
    ]) {
      const expected = await engine.answer(cachedBodyChannel, [params]);
      assert.deepEqual(expected, { success: false, error: { code, message, status: 0, retryable: false } });
      cases.push({ channel: cachedBodyChannel, params, expected, project: "envelope" });
    }
    // Feed the production sender handler synthetic provider hits for the same cached rows.
    db.updateMessage("excluded", { to_json: JSON.stringify(["excluded-lookup@example.invalid"]) });
    const lookupAddress = "history@example.invalid";
    const lookupHits = new Map([[accountId, []], ["other", []]]);
    const secrets = require("../host/mail/secrets");
    for (const id of lookupHits.keys()) secrets.setPassword(id, "synthetic-password");
    for (let index = 0; index < 55; index++) {
      const id = `history-${String(index).padStart(2, "0")}`;
      const owner = index % 2 ? "other" : accountId;
      const listSortTs = Date.UTC(2026, 2, index + 1);
      db.insertMessage({ id, accountId: owner, folderPath: "INBOX", uid: 100 + index,
        subject: `履歷 ${index}`, from: "陳É <HISTORY@EXAMPLE.INVALID>",
        rfcMessageId: index < 2 ? "<Shared-History@example.invalid>" : `<${id}@example.invalid>`,
        date: new Date(listSortTs).toISOString(), listSortTs, unread: index % 2 === 0,
        to: [`陳É <Suggest-${index % 10}@example.invalid>`],
        cc: index === 0 ? ["Copy <COPY-LOOKUP@example.invalid>",
          "tie-z@example.invalid", "tie-ä@example.invalid"] : [],
        bcc: index === 1 ? ["Blind <BLIND-LOOKUP@example.invalid>"] : [] });
      db.updateMessage(id, { gmail_id: id });
      lookupHits.get(owner).push({ providerId: id });
    }
    db.insertMessage({ id: "history-near-match", accountId, folderPath: "INBOX", uid: 170,
      subject: "Different address", from: "History <history@example.invalid.test>",
      date: "2026-06-01T00:00:00.000Z", listSortTs: Date.UTC(2026, 5, 1) });
    db.updateMessage("history-near-match", { gmail_id: "history-near-match" });
    lookupHits.get(accountId).push({ providerId: "history-near-match" });
    remote.withClient = async (owner, _password, work) => {
      assert.ok(lookupHits.has(owner.id), "Unexpected provider account");
      return work(owner.id);
    };
    remote.findFrom = async (owner, folder, address) => {
      assert.equal(address, lookupAddress);
      return { gmail: true, searched: true, messages: folder === "INBOX" ? lookupHits.get(owner) : [] };
    };
    const senderParams = { address: " HISTORY@Example.Invalid ", preferAccountId: accountId,
      currentMessageId: "shared-history@example.invalid",
      resume: { exhausted: { excluded: true } } };
    const firstSender = await engine.answer(senderChannel, [senderParams]);
    assert.equal(firstSender.success, true);
    assert.equal(firstSender.data.rows.length, 50);
    assert.equal(firstSender.data.exhausted, false);
    const nextSenderParams = { ...senderParams, resume: firstSender.data.resume };
    const nextSender = await engine.answer(senderChannel, [nextSenderParams]);
    assert.equal(nextSender.success, true);
    assert.equal(nextSender.data.exhausted, true);
    assert.deepEqual(nextSender.data.rows.map(row => row.id), ["history-04", "history-03", "history-02", "history-00"]);
    assert.equal(nextSender.data.rows.at(-1).current, true);
    for (const [params, reply] of [[senderParams, firstSender], [nextSenderParams, nextSender]]) {
      const expected = structuredClone(reply);
      expected.data.accounts = expected.data.accounts.filter(row => row.accountId !== "excluded");
      for (const key of ["cursors", "exhausted", "statuses"]) delete expected.data.resume[key].excluded;
      cases.push({ channel: senderChannel, params, expected, project: "envelope" });
    }
    const invalidSender = { address: "陳É <history@example.invalid>" };
    const invalid = await engine.answer(senderChannel, [invalidSender]);
    assert.deepEqual(invalid, { success: false, error: {
      code: "invalid", message: "That sender has no email address.", status: 0, retryable: false,
    } });
    cases.push({ channel: senderChannel, params: invalidSender, expected: invalid, project: "envelope" });
    for (const [query, length] of [["陳é", 8], ["SUGGEST-", 8], ["copy-lookup", 1],
      ["blind-lookup", 1], ["tie-", 2], ["draft-recipient", 0], ["  ", 0], [10, 0]]) {
      const params = { query };
      const expected = await engine.answer(suggestChannel, [params]);
      assert.equal(expected.success, true);
      assert.equal(expected.data.suggestions.length, length);
      if (query === "tie-") {
        assert.deepEqual(expected.data.suggestions.map(row => row.email),
          ["tie-ä@example.invalid", "tie-z@example.invalid"]);
      }
      cases.push({ channel: suggestChannel, params, expected, project: "envelope" });
    }
    for (let index = 0; index < 51; index++) {
      const id = `boundary-${String(index).padStart(2, "0")}`;
      db.insertMessage({ id, accountId, folderPath: "INBOX", uid: 200 + index,
        subject: index ? id : "Buffered subject " + "測".repeat(270),
        from: "boundary@example.invalid", rfcMessageId: `<${id}@example.invalid>`,
        date: "2026-06-01T00:00:00.000Z", listSortTs: Date.UTC(2026, 5, 1) + index });
    }
    await db.checkpoint();
    return cases;
  } finally {
    await db.close();
  }
}

async function run() {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*"] },
    (_details, done) => done({ cancel: true }));
  const cases = await baseline();
  const before = fingerprint();
  assert.ok(before.some(([name]) => name === "mail.sqlite"));
  const staged = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-search-renderer-"));
  try {
    for (const file of ["rust/desktop-fixture/events.js", "rust/desktop-macos/src/preload.js"]) {
      fs.mkdirSync(path.join(staged, path.dirname(file)), { recursive: true });
      fs.copyFileSync(path.join(root, file), path.join(staged, file));
    }
    fs.mkdirSync(path.join(staged, "renderer"));
    fs.writeFileSync(path.join(staged, "renderer/index.html"),
      '<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\'">');
    fs.writeFileSync(path.join(staged, "rust/desktop-fixture/smoke.js"), `
      const rows = ${rows.toString()};
      const page = ${page.toString()};
      const cases = ${JSON.stringify(cases)};
      const cachedBodyChannel = ${JSON.stringify(cachedBodyChannel)};
      const canonical = value => JSON.stringify(value, (_, item) =>
        item && typeof item === "object" && !Array.isArray(item)
          ? Object.fromEntries(Object.keys(item).sort().map(key => [key, item[key]])) : item);
      const check = async ({ channel, params, expected, project }) => {
        const reply = await morrow.invoke(channel, params);
        const actual = project === "envelope" ? reply : project === "page" ? page(reply.data)
          : project === "rows" ? rows(reply.data) : reply.data;
        if ((project !== "envelope" && !reply.success) || canonical(actual) !== canonical(expected)) {
          throw Error(channel + " " + JSON.stringify(params) + ": " + JSON.stringify({ actual, expected }));
        }
      };
      const rejected = (channel, params) => morrow.invoke(channel, params).then(() => false, () => true);
      const sent = cases.find(entry => entry.channel === "mail:openEmail" && entry.params.emailId === "sent");
      const readerCases = cases.filter(entry => entry.channel === "mail:openEmail" && entry.params.includeThread !== false);
      const recipientCase = cases.find(({ channel, params }) =>
        channel === ${JSON.stringify(suggestChannel)} && params.query === "copy-lookup");
      if (location.search === "?role=translate") {
        const seed = await morrow.pullTranslateSeed();
        if (seed?.reqId !== "recipient-isolation" ||
            await morrow.invoke("config:getTheme") !== null ||
            await morrow.invoke("morrow:configGetAccent") !== null) {
          throw Error("Translate did not receive its seed and boot preferences");
        }
        const error = await morrow.invoke(recipientCase.channel, recipientCase.params)
          .then(() => null, error => error.message);
        if (error !== "Unsupported channel") throw Error("Translate admitted recipient suggestions");
        return "Translate denied checkpoint recipients";
      }
      if (location.search === "?role=compose") {
        if ((await morrow.pullComposeSeed())?.subject !== "Recipient isolation") {
          throw Error("Compose did not receive its seed");
        }
        await check(recipientCase);
        morrow.on("compose:requestClose", () => morrow.allowComposeClose());
        await morrow.setComposeTitle("Compose recipient suggestions passed");
        return "Compose read checkpoint recipients";
      }
      if (location.search === "?role=reader") {
        const pulled = await morrow.pullReaderSeed();
        const entry = readerCases.find(({ params }) =>
          params.accountId === pulled.accountId && params.emailId === pulled.messageId);
        if (!entry) throw Error("Reader seed mismatch");
        await check(entry);
        for (const body of cases.filter(({ channel, params }) =>
          channel === cachedBodyChannel && params?.accountId === pulled.accountId && params?.emailId === pulled.messageId)) {
          await check(body);
        }
        if (!await rejected(cachedBodyChannel, { accountId: "other", emailId: pulled.messageId, bodyEpoch: 0 }) ||
            !await rejected(cachedBodyChannel, { accountId: pulled.accountId, emailId: "body", bodyEpoch: 0 }) ||
            !await rejected("mail:openEmail", { ...entry.params, accountId: "other" }) ||
            !await rejected("mail:openEmail", { ...entry.params, emailId: "body" }) ||
            !await rejected(${JSON.stringify(senderChannel)}, { address: "history@example.invalid" }) ||
            !await rejected(${JSON.stringify(suggestChannel)}, { query: "suggest-" }) ||
            !await rejected("mail:listThreadMessages", ${JSON.stringify(thread)}) ||
            !await rejected("mail:listFromCache", { accountId: pulled.accountId, folderId: "Sent" }) ||
            !await rejected("mail:markRead", sent.params)) throw Error("Reader admitted unrelated access");
        return "Seeded Reader bridge passed";
      }
      for (const entry of cases) await check(entry);
      const boundaryChannel = ${JSON.stringify(senderChannel)};
      const boundary = { address: "boundary@example.invalid", preferAccountId: "selected",
        currentId: "unrelated-current", currentMessageId: "<" + "x".repeat(1200) + "@example.invalid>", limit: 50 };
      const short = await morrow.invoke(boundaryChannel, { ...boundary, currentMessageId: "" });
      const requestBytes = resume => new TextEncoder().encode(
        JSON.stringify({ channel: boundaryChannel, payload: { ...boundary, resume } })).length;
      const resumeBytes = new TextEncoder().encode(JSON.stringify(short.data.resume)).length;
      if (!short.success || !short.data.resume.buffers?.selected ||
          resumeBytes > 3600 || requestBytes(short.data.resume) <= 4096) {
        throw Error("Invalid 51-message boundary fixture (" + resumeBytes + "/" +
          requestBytes(short.data.resume) + " bytes)");
      }
      const first = await morrow.invoke(boundaryChannel, boundary);
      if (!first.success || first.data.exhausted || first.data.rows.length !== 50 ||
          first.data.resume.snapshotOffset !== 50 || requestBytes(first.data.resume) > 4096) {
        throw Error("Long sender request did not get a usable continuation");
      }
      const final = await morrow.invoke(boundaryChannel, { ...boundary, resume: first.data.resume });
      if (!final.success || !final.data.exhausted || final.data.rows.length !== 1 ||
          final.data.rows[0].id !== "boundary-00") throw Error("Sender continuation lost the 51st message");

      const accounts = (await morrow.invoke("mail:listAccounts")).data;
      if (accounts.some(a => a.id === "excluded") ||
          JSON.stringify(accounts.find(a => a.id === "selected").folders.primary.map(f => f.id)) !==
            JSON.stringify(["INBOX", "Archive", "Drafts", "Sent"])) throw Error("Invalid synthetic folder catalog");
      const excluded = await morrow.invoke(cachedBodyChannel, { accountId: "excluded", emailId: "excluded", bodyEpoch: 0 });
      const absent = cases.find(({ channel, params }) => channel === cachedBodyChannel && params?.emailId === "missing");
      if (canonical(excluded) !== canonical(absent.expected)) throw Error("Nonfixture cached body was admitted");
      if (!await rejected("mail:listFromCache", { accountId: "selected", folderId: "archive" }) ||
          !await rejected("mail:search", { accountId: "excluded", query: "東京" }) ||
          !await rejected("mail:search", { folderId: "Archive", query: "東京" }) ||
          !await rejected("mail:openEmail", { ...sent.params, folderId: "sent" }) ||
          !await rejected("mail:openEmail", { ...sent.params, folderId: "Archive" }) ||
          !await rejected("mail:openEmail", { ...sent.params, accountId: "other" }) ||
          !await rejected("mail:openEmail", { ...sent.params, accountId: "excluded", emailId: "excluded" }) ||
          !await rejected("mail:listThreadMessages", { threadId: "conversation" }) ||
          !await rejected("mail:listThreadMessages", { ...${JSON.stringify(thread)}, folderId: "sent" }) ||
          !await rejected("mail:listThreadMessages", { ...${JSON.stringify(thread)}, accountId: "excluded" }) ||
          !await rejected("mail:markRead", { accountId: "selected", emailId: "subject", read: true }) ||
          !await rejected("mail:delete", { accountId: "selected", emailId: "subject" })) {
        throw Error("Invalid scope or write was admitted");
      }
      for (const [index, { params }] of readerCases.entries()) {
        await morrow.openReaderWindow({ accountId: params.accountId, messageId: params.emailId });
        for (let i = 0; await morrow.invoke("reader:smokeStatus") !== index + 1; i++) {
          if (i === 160) throw Error("Standalone Reader did not pass for " + params.emailId);
          await new Promise(resolve => setTimeout(resolve, 50));
        }
      }
      const scopedSuggestions = await morrow.invoke(${JSON.stringify(suggestChannel)}, { query: "excluded-lookup" });
      if (!scopedSuggestions.success || scopedSuggestions.data.suggestions.length) {
        throw Error("Nonfixture recipient was admitted");
      }
      const translate = await morrow.openTranslateWindow({
        reqId: "recipient-isolation", original: "Synthetic translation",
      });
      const compose = await morrow.openComposeWindow({ subject: "Recipient isolation" });
      const translateStatus = close => morrow.invoke("translate:smokeWindow", { id: translate.id, close });
      const composeCaption = close => morrow.invoke("compose:smokeWindow", { id: compose.id, close });
      const wait = async (predicate, message) => {
        for (let i = 0; i < 160; i++) {
          if (await predicate()) return;
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        throw Error(message);
      };
      await wait(async () => await translateStatus() === "passed" &&
        await composeCaption() === "Compose recipient suggestions passed — Morrow Mail",
        "Native child recipient authorization did not pass");
      await translateStatus(true);
      await composeCaption(true);
      await wait(async () => await translateStatus() === null && await composeCaption() === null,
        "Recipient isolation windows did not close");
      const bodyCount = cases.filter(entry => entry.channel === cachedBodyChannel).length;
      return cases.length + " Electron/Rust comparisons (" + bodyCount + " cached-body envelopes) and " +
        readerCases.length + " seeded Readers, the 51-message bridge boundary and Compose/Translate recipient isolation passed";
    `);
    const result = spawnSync("cargo", ["test", "--locked", "--manifest-path", "rust/desktop-macos/Cargo.toml",
      "--bin", "morrow-desktop-macos", "templates::native_mail_search_smoke", "--", "--ignored", "--nocapture"], {
      cwd: root,
      env: { ...process.env, MORROW_NATIVE_SEARCH_PROFILE: profile, MORROW_NATIVE_SEARCH_ROOT: staged,
        CARGO_NET_OFFLINE: "true" },
      encoding: "utf8", timeout: 65000,
    });
    process.stdout.write(result.stdout ?? "");
    process.stderr.write(result.stderr ?? "");
    assert.deepEqual(fingerprint(), before, "Source SHA-256 or sidecars changed");
    if (result.error) throw result.error;
    assert.equal(result.status, 0);
    assert.match(result.stderr, /WKWebView \d+ Electron\/Rust comparisons/);
    console.log("Checkpoint SHA-256 and sidecars unchanged.");
  } finally {
    fs.rmSync(staged, { recursive: true, force: true });
  }
}

app.whenReady().then(run).then(() => app.exit(), error => {
  console.error(error);
  app.exit(1);
});
