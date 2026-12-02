"use strict";

// Real Chromium paste and Electron clipboard against synthetic SQLite headers.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const Database = require("better-sqlite3");
const { app, BrowserWindow, clipboard, ipcMain, session } = require("electron");
const { createComposeHost, CHANNELS } = require("../host/compose-window");
const { COPY_CHANNEL, createCopyMailListTable } = require("../host/mail-list-table");
const { createLocalMessageLinks } = require("../host/local-message-link");
const fixture = require("./mail-performance-fixture");

const root = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-spreadsheet-"));
Object.assign(process.env, { MORROW_USER_DATA: root, MORROW_MAIL_DIR: root, MORROW_AI_CONFIG_DIR: root, MORROW_MAIL_SECRETS: "memory" });
app.setPath("userData", root);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");
app.on("window-all-closed", () => {});
const engine = require("../host/mail/engine");
const db = require("../host/mail/db");
const remote = require("../host/mail/remote");
const local = require("../host/mail/local-folders");
const gmail = { ...fixture.account, id: "spreadsheet-gmail", email: "gmail@fixture.invalid", profile: "gmail", authKind: "oauth2" };
const proofBody = "Synthetic proof body";
const payload = Buffer.from("Synthetic file");
const attachment = { id: "proof-attachment", filename: "proof.txt", mimeType: "text/plain",
  size: payload.length, storageUrl: "local:proof-attachment" };
const archiveFile = path.join(root, "local-folders.sqlite");
const account = fixture.account;
const account2 = { ...account, id: "handover", email: "handover@fixture.invalid" };
const htmlFile = path.resolve(__dirname, "../renderer/index.html");
const preloadFile = path.resolve(__dirname, "../renderer/preload.js");
const ok = data => ({ success: true, data });
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
const js = (win, code) => win.webContents.executeJavaScript(code, true);
const click = (win, selector) => js(win, `document.querySelector(${JSON.stringify(selector)}).click()`);
const header = ["From", "Subject", "Received", "Morrow link"];

async function until(win, expr) {
  for (let i = 0; i < 200; i += 1) {
    if (await js(win, expr)) return;
    await pause(25);
  }
  throw Error("Timed out waiting for " + expr + ": " + await js(win, 'JSON.stringify([$("status").textContent,$("compose-status").textContent,document.activeElement?.id])'));
}

async function seed() {
  for (const item of [account, account2]) {
    db.insertAccount(item);
    db.replaceFolders(item.id, fixture.folders);
  }
  const invoice = (uid, details) => fixture.message(uid, {
    subject: "Invoice register", date: "2026-10-26T12:00:00.000Z", dateSource: "received",
    fromDisplayName: "", ...details,
  });
  db.applyFolderSync(account.id, "INBOX", fixture.report([
    invoice(5, { id: "invoice-a", from: "財務\tTeam\nDesk", textBody: proofBody,
      htmlBody: `<p>${proofBody}</p>`, attachments: [attachment], hasAttachments: true }),
    fixture.message(4, { id: "skip", subject: "Invoice register excluded" }),
    invoice(3, { id: "invoice-b", from: "Other desk", bodyComplete: false, textBody: null, dateSource: "header" }),
    invoice(2, { id: "invoice-c", subject: 'Invoice register "資材"', from: "Supplier desk" }),
  ]));
  db.applyFolderSync(account2.id, "Sent", fixture.report([
    fixture.message(2, { id: "handover-a", subject: " =1+1\t明細", fromDisplayName: "", from: "+Supplier Desk" }),
    fixture.message(1, { id: "handover-b", subject: "  Handover\r\nsummary  ", fromDisplayName: "", from: "Alex" }),
  ]));
  db.saveBlob(attachment.id, attachment.filename, attachment.mimeType, payload);
  db.insertAccount(gmail);
  db.replaceFolders(gmail.id, fixture.folders.map(folder => ({
    ...folder, providerId: folder.path === "INBOX" ? "INBOX" : "SENT",
  })));
  db.enableGmail(gmail.id);
  db.applyGmailMessage(gmail.id, ["INBOX", "Sent"], fixture.message(1, {
    id: undefined, subject: "Gmail proof", providerId: "gmail-proof", labelIds: ["INBOX", "SENT"],
    textBody: proofBody, attachments: [attachment], hasAttachments: true,
  }));
  const raw = await remote.buildRaw({ from: "sender@fixture.invalid", to: "owner@fixture.invalid",
    subject: "Archive proof", text: proofBody, attachments: [{ filename: attachment.filename, content: payload }] });
  const store = local.createLocalStore(archiveFile);
  try {
    return store.save("archive-proof", local.ARCHIVE_ID, await local.parseArchive(raw)).message_id;
  } finally {
    store.close();
  }
}

function captureCopySql(copy) {
  const reads = [];
  const prepare = Database.prototype.prepare;
  Database.prototype.prepare = function (sql) {
    reads.push({ file: path.basename(this.name), sql });
    return prepare.call(this, sql);
  };
  try { return { result: copy(), reads }; }
  finally { Database.prototype.prepare = prepare; }
}

function assertMetadataQueries(reads) {
  assert.ok(reads.length > 0, "Expected real SQLite proof queries");
  for (const { sql } of reads) {
    assert.match(sql, /^SELECT\s/i);
    assert.doesNotMatch(sql, /\b(?:raw|body|text_body|html_body|attachments_json|prior_row_json|data|blobs|attachments)\b/i);
    if (/\bFROM (?:messages|mail_actions)\b/i.test(sql)) assert.doesNotMatch(sql, /\*/);
  }
}

async function main() {
  const outbound = [], calls = [];
  remote.withClient = async () => { outbound.push("provider"); throw Error("Unexpected provider call"); };
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  await engine.init();
  const archiveId = await seed();
  let shell, copyReads;
  const links = createLocalMessageLinks({ profileDir: root, readProof: engine.localMessageLinkProof });
  const composeHost = createComposeHost({ htmlFile, preloadFile, mode: "bundled" }).register();
  const clipboardFormats = clipboard.availableFormats();
  assert.ok(clipboardFormats.every(format => format === "text/plain"), "Use a clipboard with plain text or an empty clipboard for this fixture.");
  const previous = clipboard.readText();
  let latest;
  const writeText = text => { latest = text; clipboard.writeText(text); };
  const writeHtml = (text, html) => { latest = text; clipboard.write({ text, html }); };
  const restore = () => {
    if (latest !== undefined && clipboard.readText() === latest) {
      if (clipboardFormats.length) clipboard.writeText(previous);
      else clipboard.clear();
    }
  };

  try {
    const copyTable = createCopyMailListTable({
      allowed: event => event.sender === shell.webContents && event.senderFrame === shell.webContents.mainFrame,
      mint: links.mint, canOpenLinks: () => true, writeText,
    });
    const channels = new Set([...fs.readFileSync(preloadFile, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
    for (const channel of channels) {
      if (CHANNELS.includes(channel)) continue;
      ipcMain.handle(channel, (event, params) => {
        calls.push(channel);
        if (channel === COPY_CHANNEL) {
          const { result, reads } = captureCopySql(() => copyTable(event, params));
          copyReads = reads;
          return result;
        }
        if (channel === "app:getVersion") return "1.0.0";
        if (channel === "config:getTheme") return "light";
        if (channel === "morrow:configGetChangelogSeen") return "1.0.0";
        if (channel === "morrow:configGetOnboarding") return { status: "existing" };
        if (channel === "mail:getComposeContext") return ok({
          fromAddress: account.email, selfAddresses: [account.email], sendAs: [{ email: account.email }],
        });
        if (["mail:send", "mail:scheduleSend", "mail:readCachedBody", "mail:openEmail"].includes(channel)) assert.fail(channel);
        if (["mail:listAccounts", "mail:listFromCache", "mail:searchLocal", "mail:localFolders"].includes(channel)) {
          return engine.answer(channel, [params]);
        }
        if (channel === "mail:listFromNetwork") return engine.answer("mail:listFromCache", [params]);
        return ok([]);
      });
    }
    shell = new BrowserWindow({ show: false, webPreferences: { preload: preloadFile, contextIsolation: true, sandbox: true, backgroundThrottling: false } });
    await shell.loadFile(htmlFile);
    await until(shell, "notificationShellReady && state.accounts.filter(account => !account.isLocal).length === 3");
    await js(shell, `showMail(); selectFolder(${JSON.stringify(account.id)}, "INBOX")`);
    await until(shell, '!state.listLoading && state.emails.length === 4 && $("selection-bar").hidden');
    await js(shell, '$("search-query").value = "Invoice register"; $("search-form").requestSubmit()');
    await until(shell, '!state.listLoading && state.query && state.emails.length === 4');
    const select = id => click(shell, `[data-email-id="${id}"] .row-check`);
    const copy = async (count, order) => {
      assert.deepEqual(await js(shell, "shownEmails().filter(row => state.selectedIds.includes(row.id)).map(row => row.id)"), order);
      const start = calls.length;
      await click(shell, "#selection-copy-table");
      await until(shell, `$("status").textContent === "Copied ${count} ${count === 1 ? "row" : "rows"} as a table."`);
      assert.deepEqual(calls.slice(start).filter(name => name.startsWith("mail")), [COPY_CHANNEL]);
      assertMetadataQueries(copyReads);
      const text = clipboard.readText();
      assert.ok(clipboard.availableFormats().includes("text/plain"));
      assert.ok(!clipboard.availableFormats().includes("text/html"));
      assert.deepEqual(text.split(/\r?\n/)[0].split("\t"), header);
      return text;
    };

    await select("invoice-c");
    await select("invoice-b");
    await select("invoice-a");
    const invoiceCopy = await copy(3, ["invoice-a", "invoice-b", "invoice-c"]);
    const invoiceRows = invoiceCopy.split(/\r?\n/).slice(1).map(row => row.split("\t"));
    assert.deepEqual(invoiceRows.map(row => row.slice(0, 3)), [
      ["財務 Team Desk", "Invoice register", "2026-10-26T12:00:00.000Z"],
      ["Other desk", "Invoice register", ""],
      ["Supplier desk", '"Invoice register ""資材"""', "2026-10-26T12:00:00.000Z"],
    ]);
    assert.deepEqual(invoiceRows.map(row => links.resolve(row[3])?.messageId), ["invoice-a", undefined, "invoice-c"]);
    assert.equal(invoiceRows[1][3], "");
    const connected = engine.readLocalMessageLink(links.resolve(invoiceRows[0][3])).data.email;
    assert.equal(connected.textBody, proofBody);
    assert.equal(connected.attachments[0].filename, attachment.filename);
    await js(shell, `$("search-query").value = ""; applySearch(); selectFolder(${JSON.stringify(account.id)}, "Sent")`);
    await until(shell, '!state.listLoading && !state.query && state.folderId === "Sent" && $("selection-bar").hidden');
    await js(shell, 'selectFolder("handover", "Sent")');
    await until(shell, '!state.listLoading && state.emails.length === 2 && $("selection-bar").hidden');
    await select("handover-b");
    await select("handover-a");
    const handoverCopy = await copy(2, ["handover-a", "handover-b"]);
    const handoverRows = handoverCopy.split(/\r?\n/).slice(1).map(row => row.split("\t"));
    assert.deepEqual(handoverRows.map(row => row.slice(0, 3)), [
      ["'+Supplier Desk", "' =1+1 明細", ""], ["Alex", "  Handover summary  ", ""],
    ]);
    assert.deepEqual(handoverRows.map(row => links.resolve(row[3])?.messageId), ["handover-a", "handover-b"]);
    await js(shell, `selectFolder(${JSON.stringify(account.id)}, "INBOX")`);
    await until(shell, '!state.listLoading && $("selection-bar").hidden');

    if (process.env.MORROW_SPREADSHEET_RECEIPTS) {
      const evidence = process.env.MORROW_SPREADSHEET_RECEIPTS;
      fs.writeFileSync(path.join(evidence, "invoice.tsv"), invoiceCopy, { mode: 0o600 });
      fs.writeFileSync(path.join(evidence, "handover.tsv"), handoverCopy, { mode: 0o600 });
    }

    const gmailCopies = db.gmailCopies(gmail.id, "gmail-proof");
    const gmailInbox = gmailCopies.find(row => row.folder_path === "INBOX");
    const gmailSent = gmailCopies.find(row => row.folder_path === "Sent");
    await js(shell, `selectFolder(${JSON.stringify(gmail.id)}, "INBOX")`);
    await until(shell, `!state.listLoading && state.emails[0]?.id === ${JSON.stringify(gmailInbox.id)}`);
    await select(gmailInbox.id);
    const gmailUrl = (await copy(1, [gmailInbox.id])).split("\t").at(-1);
    assert.ok(copyReads.some(({ sql }) => /SELECT id FROM messages WHERE account_id = \? AND gmail_id/.test(sql)));
    const gmailOpened = engine.readLocalMessageLink(links.resolve(gmailUrl)).data.email;
    assert.equal(gmailOpened.textBody, proofBody);
    assert.equal(gmailOpened.attachments[0].filename, attachment.filename);

    db.insertMailAction({ id: "other-label-move", batchId: "gmail-test", messageId: gmailSent.id, accountId: gmail.id,
      generation: 1, intentJson: '{"kind":"remove"}', priorJson: "{}", priorRowJson: JSON.stringify(gmailSent),
      sourceJson: "{}", phase: "accepted", createdAt: Date.now() });
    assert.equal((await copy(1, [gmailInbox.id])).split("\t").at(-1), "");
    assert.equal(links.resolve(gmailUrl), null);

    await js(shell, `loadLocalFolders().then(() => selectFolder(${JSON.stringify(local.ACCOUNT_ID)}, ${JSON.stringify(local.ARCHIVE_ID)}))`);
    await until(shell, `!state.listLoading && state.emails[0]?.id === ${JSON.stringify(archiveId)}`);
    await select(archiveId);
    const archiveUrl = (await copy(1, [archiveId])).split("\t").at(-1);
    assert.ok(copyReads.some(({ file, sql }) => file === "local-folders.sqlite" && /raw_sha/.test(sql)));
    const archiveTarget = { accountId: local.ACCOUNT_ID, messageId: archiveId };
    assert.deepEqual(links.resolve(archiveUrl), archiveTarget);
    const legacyUrl = links.mint(archiveTarget);
    assert.deepEqual(links.resolve(legacyUrl), archiveTarget);
    const archived = engine.readLocalMessageLink(links.resolve(archiveUrl)).data.email;
    assert.equal(archived.textBody.trim(), proofBody);
    assert.equal(archived.attachments[0].filename, attachment.filename);
    const archiveDb = new Database(archiveFile);
    try {
      // A stale list row still offers the link input. The host must blank it.
      archiveDb.prepare("UPDATE messages SET folder_id=? WHERE id=?").run(local.TRASH_ID, archiveId);
      assert.equal((await copy(1, [archiveId])).split("\t").at(-1), "");
      assert.equal(links.resolve(archiveUrl), null);
      archiveDb.prepare("UPDATE messages SET folder_id=? WHERE id=?").run(local.ARCHIVE_ID, archiveId);
      for (const [sql, original] of [
        ["UPDATE attachments SET data=? WHERE message_id=?", payload],
        ["UPDATE messages SET raw=? WHERE id=?", archiveDb.prepare("SELECT raw FROM messages WHERE id=?").get(archiveId).raw],
        ["UPDATE messages SET body=? WHERE id=?", archiveDb.prepare("SELECT body FROM messages WHERE id=?").get(archiveId).body],
      ]) {
        archiveDb.prepare(sql).run("changed", archiveId);
        assert.equal(links.resolve(archiveUrl), null);
        assert.equal(links.resolve(legacyUrl), null);
        archiveDb.prepare(sql).run(original, archiveId);
        assert.deepEqual(links.resolve(archiveUrl), archiveTarget);
      }
    } finally {
      archiveDb.close();
    }
    console.log("PASS: SQLite copy projects metadata only for connected, Gmail label copies, and Local Folders; valid links open, stale sources are blank, corrupt archive bytes fail on open");

    const compose = composeHost.records.get(composeHost.open({
      accountId: account.id, kind: "new", subject: "Fixture table", body: "Before after",
    }).id).win;
    await until(compose, '$("compose").open && !state.composeInitializing && !$("compose-paste-table-open").disabled');
    const caret = () => js(compose, `(() => {
      const editor = $("compose-editor");
      editor.focus();
      const node = document.createTreeWalker(editor, NodeFilter.SHOW_TEXT).nextNode();
      document.getSelection().collapse(node, 7);
    })()`);
    const body = () => js(compose, '$("compose-editor").innerHTML');
    const open = () => click(compose, "#compose-paste-table-open");
    const paste = async () => {
      await js(compose, `$("compose-paste-table-text").focus(); window.fixturePastedInto = "";
        window.addEventListener("paste", event => { window.fixturePastedInto = event.target.id; }, { once: true });`);
      compose.webContents.paste();
      await until(compose, 'window.fixturePastedInto === "compose-paste-table-text"');
    };
    assert.equal((await js(compose, `window.morrow.invoke(${JSON.stringify(COPY_CHANNEL)}, [])`))?.ok, false);
    await js(compose, '$("compose-to").value = "buyer@example.test"; $("compose-to").dispatchEvent(new Event("input"))');

    const original = await body();
    const facilities = 'Room\tHours\tNotes\r\n香港\t\t"<img src=x onerror=""alert(1)"">"\r\nSouth\t"  9–5\nWeekdays"\t=1+1';
    writeHtml(facilities, '<p>Clipboard HTML must be ignored <img src="https://example.test/image"></p>');
    await caret();
    await open();
    await until(compose, '$("compose-paste-table").open');
    await paste();
    await until(compose, '!$("compose-paste-table-insert").disabled');
    const cells = scope => js(compose, `[...document.querySelectorAll(${JSON.stringify(scope + " tr")})].map(row => [...row.cells].map(cell => cell.innerText))`);
    assert.deepEqual(await cells("#compose-paste-table-preview"), [
      ["Room", "Hours", "Notes"], ["香港", "", '<img src=x onerror="alert(1)">'], ["South", "  9–5\nWeekdays", "=1+1"],
    ]);
    await click(compose, "#compose-paste-table-cancel");
    assert.equal(await body(), original);
    assert.deepEqual(await js(compose, "[document.activeElement.id, document.getSelection().anchorOffset]"), ["compose-editor", 7]);
    await open();
    await paste();
    await until(compose, '!$("compose-paste-table-insert").disabled');
    await click(compose, "#compose-paste-table-insert");
    assert.match(await body(), /Before [\s\S]*<table[\s\S]*after/);
    assert.equal(await js(compose, '$("compose-editor").querySelectorAll("img").length'), 0);
    await click(compose, "#compose-send");
    await until(compose, '$("compose-preview").open');
    const preview = await cells("#compose-preview-body");
    assert.deepEqual(preview[1], ["香港", "", '<img src=x onerror="alert(1)">']);
    assert.match(preview[2][1], /9–5\nWeekdays/);
    assert.equal(preview[2][2], "=1+1");
    await click(compose, "#compose-preview-cancel");
    await until(compose, '!$("compose-preview").open');
    await js(compose, '$("compose-editor").focus(); document.execCommand("undo")');
    assert.equal(await body(), original);

    await caret();
    writeText("Product\tQty\tDelivery\nPaper\t2");
    await open();
    await paste();
    await until(compose, '$("compose-paste-table-status").textContent === "Row 2 has 2 cells. Expected 3."');
    assert.equal(await js(compose, '$("compose-paste-table-insert").disabled'), true);
    writeText("Product\tQty\tDelivery\nPaper\t2\tThursday");
    await paste();
    await until(compose, '!$("compose-paste-table-insert").disabled');
    await click(compose, "#compose-paste-table-insert");
    assert.deepEqual(await cells("#compose-editor"), [["Product", "Qty", "Delivery"], ["Paper", "2", "Thursday"]]);
    await js(compose, '$("compose-editor").focus(); document.execCommand("undo")');
    assert.equal(await body(), original);

    await caret();
    writeText("ordinary plain <b> & text");
    compose.webContents.paste();
    await until(compose, '$("compose-editor").textContent.includes("ordinary plain <b> & text")');
    assert.equal(await js(compose, '$("compose-editor").querySelectorAll("table, b").length'), 0);
    await js(compose, 'document.execCommand("undo")');
    await caret();
    writeHtml("bold fallback", "<strong>ordinary rich paste</strong>");
    compose.webContents.paste();
    await until(compose, '$("compose-editor").querySelector("strong, b")?.textContent === "ordinary rich paste"');
    assert.deepEqual(outbound, []);
    console.log("PASS: native clipboard, SQLite search/folder copy, focus and Undo, Compose/Preview Send table, ordinary plain/rich paste, zero outbound");
  } finally {
    for (const win of BrowserWindow.getAllWindows()) win.destroy();
    restore();
  }
}

const watchdog = setTimeout(() => { console.error("Spreadsheet clipboard smoke timed out."); app.exit(1); }, 45_000);
app.whenReady().then(main).then(() => 0, error => { console.error(error); return 1; }).then(async code => {
  try {
    engine.closeLocalArchiveForTest();
    await db.close();
    fs.rmSync(root, { recursive: true, force: true });
  } catch (error) {
    console.error(error);
    code = 1;
  } finally {
    clearTimeout(watchdog);
    app.exit(code);
  }
});
