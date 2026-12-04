"use strict";

// Real Electron renderer/preload and the production SQLite handlers. Synthetic
// mailbox data only; no live provider clients, accounts or credentials.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { performance } = require("node:perf_hooks");
const { app, BrowserWindow, ipcMain, session } = require("electron");
app.on("window-all-closed", () => {});
const fixture = require("./mail-performance-fixture");

// Optional two-process smoke: run "seed" then "verify" with the same fresh fixture directory.
const phase = process.env.MORROW_RETRIEVAL_PHASE;
const baseline = process.env.MORROW_BASELINE === "1";
const prefix = path.join(os.tmpdir(), "morrow-mail-retrieval-");
const temp = phase ? process.env.MORROW_RETRIEVAL_FIXTURE_DIR : fs.mkdtempSync(prefix);
if (phase && (!["seed", "verify"].includes(phase) || !temp || !path.resolve(temp).startsWith(prefix)
    || !fs.existsSync(temp) || fs.realpathSync(temp) !== path.join(fs.realpathSync(os.tmpdir()), path.basename(temp)))) {
  throw new Error("Use a fresh morrow-mail-retrieval-* fixture directory under the system temp directory.");
}
Object.assign(process.env, { TZ: "UTC", MORROW_MAIL_DIR: temp, MORROW_USER_DATA: temp,
  MORROW_AI_CONFIG_DIR: temp, MORROW_MAIL_SECRETS: "memory" });
app.setPath("userData", temp);
app.disableHardwareAcceleration();
app.commandLine.appendSwitch("disable-background-networking");

const rustOptIn = "MORROW_CACHED_MAIL_PAGE_RUST";
const rustBinary = process.env[rustOptIn];
delete process.env[rustOptIn];
const rustReads = [];
let afterRustRead;
if (rustBinary) {
  assert.ok(path.isAbsolute(rustBinary) && fs.existsSync(rustBinary));
  const childProcess = require("node:child_process");
  const execFile = childProcess.execFile;
  childProcess.execFile = (file, args, options, callback) => {
    if (file !== rustBinary && file !== rustBinary + ".missing") return execFile(file, args, options, callback);
    return execFile(file, args, options, (error, stdout, stderr) => {
      assert.equal(path.dirname(fs.realpathSync(args[0])), fs.realpathSync(temp));
      assert.ok(args[0].endsWith(".sqlite.live"), "Read the live working database");
      rustReads.push(error ? error.code : JSON.parse(stdout).length);
      afterRustRead?.();
      callback(error, stdout, stderr);
    });
  };
}
const engine = require("../host/mail/engine");
const ipc = require("../host/ipc").createIpc(path.join(temp, "retrieval-ipc.log"));
const db = require("../host/mail/db");
const local = require("../host/mail/local-folders");
const remote = require("../host/mail/remote");

const calls = [], outbound = [];
remote.withClient = async () => { outbound.push("mail client"); throw new Error("Unexpected provider client"); };
global.fetch = async () => { outbound.push("fetch"); throw new Error("Unexpected fetch"); };
const html = path.resolve(__dirname, "../renderer/index.html");
const preload = path.resolve(__dirname, "../renderer/preload.js");
const ask = (channel, params) => engine.answer(channel, [params]);
const ok = data => ({ success: true, data });
const nested = "Projects/Receipts";
const previewFolder = "Search previews";
const connectedFolders = [...fixture.folders, { path: "Projects", name: "Client projects" },
  { path: nested, name: "Receipts" }, { path: "Deep", name: "Deep" }, { path: previewFolder, name: previewFolder }];
const realFile = { hasAttachments: true, attachments: [{ id: "file", filename: "receipt.pdf" }] };
const inlineLogo = { attachments: [{ id: "logo", filename: "logo.png", isInlineFromApi: true, contentId: "logo" }] };
const make = (id, uid, subject, props = {}) => fixture.message(uid, {
  id, rfcMessageId: `<${id}@fixture.invalid>`, threadId: id, subject,
  date: "2026-10-26T12:00:00.000Z", dateSource: "header", ...props,
});
const fakeMarkup = '<img src=x onerror="window.previewMarkupRan=true">';
const bodyMatch = "ＢＡＮＫ De\u0301tail";
const searchableBody = "Background context. ".repeat(20) + bodyMatch + " " + fakeMarkup + " End of message.";

function seed() {
  for (const id of ["office", "club"]) {
    db.insertAccount({ ...fixture.account, id, email: id + "@fixture.invalid", displayName: id === "office" ? "Work Mail" : "Club Mail" });
    db.replaceFolders(id, [...connectedFolders, { path: "Vanishing", name: "Vanishing" }]);
    db.applyFolderSync(id, nested, fixture.report([make(id + "-receipt", 1, "Retrieval needle receipt")]));
  }
  db.applyFolderSync("office", "INBOX", fixture.report([
    make("file", 1, "Retrieval needle target", { ...realFile, unread: true }),
    make("incomplete", 2, "Cached header with file", { hasAttachments: true, bodyComplete: false, textBody: null }),
    make("inline", 3, "Inline logo only", inlineLogo),
    make("legacy-inline", 4, "Legacy inline only", { hasAttachments: true, attachments: [{ id: "logo", contentId: "logo", storageUrl: "local:logo" }] }),
    ...Array.from({ length: 202 }, (_, i) => make("fill-" + i, 5 + i, "Filler " + i,
      i === 2 ? { listSortTs: 6 } : {})),
  ]));
  db.applyFolderSync("office", "Vanishing", fixture.report([make("gone", 1, "Retrieval needle disappeared")]));
  db.applyFolderSync("club", "INBOX", fixture.report([make("club-inbox", 300, "Club inbox")]));
  db.applyFolderSync("office", previewFolder, fixture.report([
    make("preview-subject", 1, "Bank details for Friday", { from: "Bank Desk <sender@fixture.invalid>", textBody: "Bank transfer via the side entrance." }),
    make("preview-sender", 2, "Payment information", { from: "Bank Desk <sender@fixture.invalid>", textBody: "Confirm the detail before payment." }),
    make("preview-body", 3, "Payment instructions", { textBody: searchableBody }),
    make("preview-header", 4, "Bank detail pending", { bodyComplete: false, textBody: null, snippet: "" }),
    make("preview-partial", 5, "Payment reminder", { bodyComplete: false, textBody: null, snippet: "Cached bank detail fragment" }),
    make("preview-decoy", 6, "Riverbank detail", { textBody: "The hillside entrance." }),
  ]));
  for (let first = 1; first <= 6401; first += 200) {
    const messages = Array.from({ length: Math.min(200, 6402 - first) }, (_, i) => {
      const uid = first + i;
      return uid === 6401 ? make("deep-target", uid, "Zulu pagination marker", { unread: true })
        : make("deep-" + uid, uid, "Alpha cached message " + uid);
    });
    db.applyFolderSync("office", "Deep", fixture.report(messages));
  }
}

async function seedLocalReceipts() {
  const store = local.createLocalStore(path.join(temp, "local-folders.sqlite"));
  try {
    const receipts = {};
    for (const name of ["Office", "Club"]) {
      const parentId = store.manageFolder({ action: "create", name }).id;
      const folderId = store.manageFolder({ action: "create", name: "Receipts", parentId }).id;
      const raw = Buffer.from(`From: sender@fixture.invalid\r\nSubject: Local verification ${name}\r\n\r\nFixture message`);
      const archive = await local.parseArchive(raw, {});
      receipts[name] = { folderId, messageId: store.save(name, folderId, archive).message_id };
    }
    return receipts;
  } finally {
    store.close();
  }
}

async function run() {
  session.defaultSession.webRequest.onBeforeRequest({ urls: ["http://*/*", "https://*/*", "ws://*/*", "wss://*/*"] },
    (request, reply) => { outbound.push(request.url); reply({ cancel: true }); });
  await engine.init();
  if (phase !== "verify") seed();
  const localReceipts = phase !== "verify" && await seedLocalReceipts();
  let delayedReveal;
  const settings = new Map();
  const names = new Set([...fs.readFileSync(preload, "utf8").matchAll(/"([a-zA-Z][\w-]*:[^"\n]{1,180})"/g)].map(match => match[1]));
  for (const channel of names) ipcMain.handle(channel, (event, params) => {
    switch (channel) {
      case "app:getVersion": return "1.0.0";
      case "config:getTheme": return "light";
      case "morrow:configGetChangelogSeen": return "1.0.0";
      case "morrow:configGetOnboarding": return { status: "existing" };
      case "mail:listAccounts":
      case "mail:localFolders": return ask(channel, params);
      case "mail:openEmail":
      case "mail:readCachedBody":
      case "mail:listFromCache":
      case "mail:searchLocal": {
        calls.push({ channel, params });
        const handle = () => ipc.handle(event, channel, params);
        if (params?.revealId && delayedReveal) return delayedReveal.then(handle);
        return handle();
      }
      case "mail:listFromNetwork":
        if (params?.filterAttachments || params?.cacheOnly || params?.revealId) outbound.push(channel);
        return ask("mail:listFromCache", { ...params, cacheOnly: true });
      default:
        if (/^morrow:configSetMail(?:Column|Hidden)/.test(channel)) {
          settings.set(channel.replace("configSet", "configGet"), params);
          return true;
        }
        return settings.get(channel) ?? ok([]);
    }
  });
  let win;
  const js = code => win.webContents.executeJavaScript(code);
  const click = id => js(`$(${JSON.stringify(id)}).click()`);
  const change = (id, value) => js(`$(${JSON.stringify(id)}).value = ${JSON.stringify(value)}; $(${JSON.stringify(id)}).dispatchEvent(new Event("change"))`);
  const search = (query, date = "") => js(`$("search-query").value = ${JSON.stringify(query)}; $("search-date-from").value = ${JSON.stringify(date)}; $("search-form").requestSubmit()`);
  const reveal = id => js(`document.querySelector('[data-email-id="${id}"] [data-action="show-in-folder"]').click()`);
  async function until(expr) {
    for (let i = 0; i < 240; i++) {
      if (await js(`Boolean(${expr})`)) return;
      await new Promise(resolve => setTimeout(resolve, 25));
    }
    throw new Error(`Timed out: ${expr}. View ${await js('JSON.stringify([state.accountId,state.folderId,state.query,state.listOffset,state.listTotal,$("status").textContent,$("retrieval-status").textContent])')}`);
  }
  const ready = n => until(`!state.listLoading && state.emails.length === ${n}`);
  const timings = {};
  async function measure(name, action, settled) {
    const start = performance.now();
    await action();
    await settled();
    if (baseline) timings[name] = Math.round((performance.now() - start) * 100) / 100;
  }
  const ids = () => js("state.emails.map(row => row.id)");
  const location = id => js(`document.querySelector('[data-email-id="${id}"] [data-mail-column="location"]')?.textContent`);
  async function open() {
    win = new BrowserWindow({ show: false, width: 950, height: 850, webPreferences: { preload,
      contextIsolation: true, sandbox: true, backgroundThrottling: false } });
    await win.loadFile(html);
    await until("notificationShellReady && state.accounts.length === 2");
  }

  async function verifyRustCachedPages() {
    const inbox = { accountId: "office", folderId: "INBOX", limit: 200, cacheOnly: true };
    const invoke = query => js(`window.morrow.invoke("mail:listFromCache", ${JSON.stringify(query)})`);
    async function read(query, executable) {
      const before = rustReads.length;
      if (executable) process.env[rustOptIn] = executable;
      try {
        const start = performance.now();
        const reply = await invoke(query);
        return { reply, ms: performance.now() - start, reads: rustReads.slice(before) };
      } finally {
        delete process.env[rustOptIn];
      }
    }
    async function parity(query, expectedReads, executable = rustBinary) {
      const legacy = await read(query);
      assert.deepEqual(legacy.reads, []);
      const native = await read(query, executable);
      assert.deepEqual(native.reads, expectedReads);
      assert.deepEqual(native.reply, legacy.reply);
      return native.reply;
    }

    const first = await parity(inbox, [200]);
    assert.equal(first.success, true);
    assert.equal(first.data.total, 206);
    assert.ok(first.data.nextCursor);
    const pageTwo = { ...inbox, offset: 200 };
    const offsetPage = await parity(pageTwo, [6]);
    const cursorPage = await parity({ ...pageTwo, pageCursor: first.data.nextCursor }, [6]);
    assert.deepEqual(cursorPage, offsetPage);
    assert.equal(first.data.emails.at(-1).id, "fill-2");
    assert.equal(cursorPage.data.emails[0].id, "fill-1");
    assert.equal(new Set([...first.data.emails, ...cursorPage.data.emails].map(email => email.id)).size, 206);
    assert.equal((await parity({ ...pageTwo, pageCursor: { ...first.data.nextCursor, offset: 0 } }, [6])).data.cursorReset, true);
    const ascending = await parity({ ...inbox, sortDirection: "asc" }, [200]);
    const descending = [...first.data.emails, ...cursorPage.data.emails].map(email => email.id);
    assert.deepEqual(ascending.data.emails.map(email => email.id), descending.reverse().slice(0, 200));
    const empty = await parity({ ...inbox, folderId: "Sent" }, [0]);
    assert.deepEqual(empty.data.emails, []);
    const invalid = await parity({ ...inbox, revealId: "missing" }, []);
    assert.equal(invalid.error.code, "email-gone");
    await parity({ ...inbox, filterAttachments: true }, []);
    await parity(inbox, ["ENOENT"], rustBinary + ".missing");
    db.setSnooze("office", "fill-201", "2099-01-01T00:00:00.000Z");
    try {
      const snoozed = await parity(inbox, [200]);
      assert.equal(snoozed.data.total, 205);
      assert.ok(!snoozed.data.emails.some(email => email.id === "fill-201"));
    } finally {
      db.clearSnooze("office", "fill-201");
    }

    const race = { ...inbox, folderId: "Sent" };
    afterRustRead = () => db.applyFolderSync("office", "Sent", fixture.report([make("new-sent", 1, "Fresh fixture")]));
    try {
      const native = await read(race, rustBinary);
      assert.deepEqual(native.reads, [0]);
      assert.equal(native.reply.data.total, 1);
      assert.equal(native.reply.data.emails[0].id, "new-sent");
      assert.deepEqual(native.reply, (await read(race)).reply);
    } finally {
      afterRustRead = undefined;
    }

    const expected = (await read(inbox)).reply;
    const samples = { js: [], rust: [] };
    for (let i = 0; i < 20; i++) {
      const order = i % 2 ? ["rust", "js"] : ["js", "rust"];
      for (const name of order) {
        const sample = await read(inbox, name === "rust" ? rustBinary : undefined);
        assert.deepEqual(sample.reads, name === "rust" ? [200] : []);
        assert.deepEqual(sample.reply, expected);
        samples[name].push(sample.ms);
      }
    }
    const latency = values => {
      values.sort((a, b) => a - b);
      return { p50Ms: Number(values[9].toFixed(2)), p95Ms: Number(values[18].toFixed(2)) };
    };
    console.log(JSON.stringify({ cachedPageParity: "passed", rounds: 20, rows: 200,
      js: latency(samples.js), rust: latency(samples.rust) }));
  }

  await open();
  if (phase === "verify") {
    await verifySavedSearches();
    return;
  }
  if (rustBinary) await verifyRustCachedPages();
  await verifySearchPreviews();
  const beforeInbox = rustReads.length;
  if (rustBinary) process.env[rustOptIn] = rustBinary;
  try {
    await measure("inboxListMs", () => js('showMail(); selectFolder("office", "INBOX")'), () => ready(200));
    if (rustBinary) assert.ok(rustReads.slice(beforeInbox).includes(200), "Inbox renderer used the Rust page");
    assert.equal(await js("state.listTotal"), 206);
  } finally {
    delete process.env[rustOptIn];
  }
  assert.ok(!(await ids()).includes("file"));
  await measure("attachmentFilterMs", () => click("list-has-files"), () => ready(2));
  assert.deepEqual(await ids(), ["incomplete", "file"]);
  assert.equal(await js("state.listTotal"), 2);
  assert.equal(await js('document.querySelectorAll(".mail-attachment-prefix").length'), 2);
  assert.ok(calls.some(({ params }) => params?.filterAttachments && params.cacheOnly));
  await click("list-has-files");
  await ready(200);
  assert.equal(await js("state.listTotal"), 206);
  assert.equal(calls.at(-1).params.cacheOnly, true);

  await js('selectAllInbox(false)');
  await until('!state.listLoading && state.allInbox && state.listTotal === 207');
  await click("mail-columns-open");
  await js('document.querySelector("[data-visibility=location]").click()');
  assert.match(await location("club-inbox"), /Club Mail.*club@fixture.invalid.*Inbox/);
  await js('document.querySelector("[data-visibility=location]").click()');
  assert.equal(await location("club-inbox"), undefined);
  await js('document.querySelector("[data-visibility=location]").click(); $("mail-columns").close()');
  await measure("pageTwoMs", () => click("list-next"), () => until('!state.listLoading && state.listOffset === 200'));
  assert.match(await location("file"), /office@fixture.invalid.*Inbox/);
  await js('loadList()');
  assert.match(await location("file"), /office@fixture.invalid.*Inbox/);
  await measure("localSearchMs", () => search("retrieval needle"), () => ready(4));
  assert.match(await location("office-receipt"), /office@fixture.invalid.*Client projects › Receipts/);
  assert.match(await location("club-receipt"), /club@fixture.invalid.*Client projects › Receipts/);
  win.setSize(650, 850);
  assert.match(await js(`(() => {
    const button = document.querySelector('[data-email-id="club-receipt"] button.message');
    button.focus();
    return document.activeElement.textContent;
  })()`), /club@fixture.invalid.*Client projects › Receipts/);
  assert.match(await js(`(() => {
    const folderList = state.accounts.find(account => account.id === "club").folders;
    const original = folderList.more;
    folderList.more = original.filter(folder => folder.id !== "Projects/Receipts");
    renderList();
    const location = document.querySelector('[data-email-id="club-receipt"] [data-mail-column="location"]').textContent;
    folderList.more = original;
    renderList();
    return location;
  })()`), /Folder unavailable/);
  await reveal("file");
  await until('!state.query && state.listOffset === 200 && document.activeElement.closest(".message-row")?.dataset.emailId === "file"');
  assert.equal(await js('state.emails.find(row => row.id === "file").unread'), true);
  assert.equal(db.messageById("file").unread, 1);
  assert.equal(await js("state.email"), null);
  assert.ok(calls.some(({ params }) => params?.revealId === "file" && params.offset === 200));

  await search("retrieval needle");
  await ready(4);
  let release;
  delayedReveal = new Promise(resolve => { release = resolve; });
  await reveal("file");
  await search("filler");
  await ready(100);
  delayedReveal = null;
  release();
  await until('!state.busy');
  assert.equal(await js("state.query"), "filler");
  assert.match(await js('$("retrieval-status").textContent'), /search changed/);
  await search("retrieval needle");
  await ready(4);
  db.replaceFolders("office", connectedFolders);
  await reveal("gone");
  await until('$("retrieval-status").textContent.includes("no longer available")');
  assert.equal(await js("state.query"), "retrieval needle");

  await change("search-account", "office");
  await ready(2);
  await change("search-folder", nested);
  await ready(1);
  assert.deepEqual(await ids(), ["office-receipt"]);
  await search("retrieval needle", "2026-10-26");
  await ready(1);
  await click("saved-search-add");
  await js('$("saved-search-name").value = "Receipts today"; $("saved-search-form").requestSubmit()');
  await until('$("saved-search").selectedOptions[0].text === "Receipts today"');
  await click("saved-search-rename");
  await js('$("saved-search-name").value = "October receipts"; $("saved-search-form").requestSubmit()');
  await until('$("saved-search").selectedOptions[0].text === "October receipts"');
  await search("nonsuch");
  await ready(0);
  await click("saved-search-add");
  await js('$("saved-search-name").value = "Empty search"; $("saved-search-form").requestSubmit()');
  await until('$("saved-search").selectedOptions[0].text === "Empty search"');
  await click("saved-search-delete");
  await until('$("saved-search").options.length === 1');

  await change("search-account", local.ACCOUNT_ID);
  await search("local verification");
  await ready(2);
  assert.equal(calls.at(-1).params.includeSearchPreview, undefined);
  assert.ok(await js('state.emails.every(row => !Object.hasOwn(row, "searchPreview"))'));
  for (const [name, { folderId, messageId }] of Object.entries(localReceipts)) {
    const expected = name + " › Receipts";
    assert.ok((await location(messageId)).endsWith(expected));
    assert.equal(await js(`[...$("search-folder").options].find(option => option.value === ${JSON.stringify(folderId)}).textContent`), expected);
  }
  for (const { folderId, messageId } of Object.values(localReceipts)) {
    await change("search-folder", folderId);
    await ready(1);
    assert.deepEqual(await ids(), [messageId]);
  }

  await change("search-account", "office");
  await search("pagination marker");
  await ready(1);
  await js('changeMailListSort("subject")');
  const revealStart = calls.length;
  let releasePage;
  delayedReveal = new Promise(resolve => { releasePage = resolve; });
  const cancelled = js('showSearchResultInFolder(state.emails[0])');
  await until('!$("retrieval-cancel-reveal").hidden');
  await click("retrieval-cancel-reveal");
  delayedReveal = null;
  releasePage();
  await cancelled;
  assert.deepEqual(await ids(), ["deep-target"]);
  assert.equal(await js("state.query"), "pagination marker");
  assert.match(await js('$("retrieval-status").textContent'), /Stopped looking/);
  assert.equal(calls.slice(revealStart).filter(({ params }) => params?.revealId === "deep-target").length, 1);

  await measure("page33RevealMs", () => reveal("deep-target"), () =>
    until('!state.query && state.listOffset === 6400 && document.activeElement.closest(".message-row")?.dataset.emailId === "deep-target"'));
  assert.equal(await js("state.listTotal"), 6401);
  assert.equal(db.messageById("deep-target").unread, 1);
  assert.equal(await js("state.email"), null);
  assert.ok(calls.some(({ params }) => params?.revealId === "deep-target" && params.offset === 6400
    && params.sortBy === "subject" && params.sortDirection === "asc" && params.cacheOnly));
  const prepared = (await ask("mail:listFromCache", {
    accountId: "office", folderId: "Deep", offset: 6400, limit: 200,
    sortBy: "subject", sortDirection: "asc", cacheOnly: true,
  })).data;
  const beforePrepared = calls.length;
  await js(`loadList(false, 6400, ${JSON.stringify(prepared)})`);
  assert.deepEqual(await ids(), ["deep-target"]);
  assert.equal(calls.length, beforePrepared);

  if (phase === "seed") {
    assert.deepEqual(outbound, []);
    session.defaultSession.flushStorageData();
    console.log("mail-retrieval-electron-seeded: files, SQLite folder paths, page 33 reveal, cancellation, prepared page, saved definition");
    return;
  }
  win.destroy();
  await open();
  await verifySavedSearches();
  if (baseline) {
    assert.equal(Object.keys(timings).length, 5);
    assert.ok(Object.values(timings).every(ms => Number.isFinite(ms) && ms > 0));
    console.log(JSON.stringify(timings));
  }

  async function verifySearchPreviews() {
    const compactList = await js("state.prefs.compactList");
    const snippet = id => js(`document.querySelector('[data-email-id="${id}"] .snippet')?.textContent`);
    await js(`showMail(); selectFolder("office", ${JSON.stringify(previewFolder)})`);
    await ready(6);
    await js("state.prefs.compactList = false; renderList()");
    assert.equal(await snippet("preview-body"), "Synthetic snippet");
    const start = calls.length;
    await search("bank detail");
    await ready(5);
    const { params } = calls.slice(start).find(call => call.channel === "mail:searchLocal");
    assert.equal(params.includeSearchPreview, true);
    const plain = await ask("mail:searchLocal", { ...params, includeSearchPreview: false });
    assert.equal(plain.success, true);
    assert.deepEqual(await ids(), plain.data.map(row => row.id));
    assert.ok(plain.data.every(row => !Object.hasOwn(row, "searchPreview")));
    assert.deepEqual(await js("state.emails.map(({ searchPreview, ...row }) => row)"), plain.data);
    assert.match(await snippet("preview-subject"), /^Subject match: Bank details/);
    assert.match(await snippet("preview-sender"), /^Sender match: Bank Desk/);
    assert.match(await snippet("preview-header"), /^Subject match \(full body unavailable\): Bank detail/);
    assert.match(await snippet("preview-partial"), /^Body match \(partial cache\): Cached bank detail fragment · office@fixture.invalid$/);
    const bodySnippet = await snippet("preview-body");
    assert.ok(bodySnippet.startsWith("Body match (cached excerpt): …"));
    assert.ok(bodySnippet.includes(bodyMatch + " " + fakeMarkup));
    assert.equal(await js(`document.querySelector('[data-email-id="preview-body"] .snippet').childElementCount`), 0);
    assert.equal(await js("window.previewMarkupRan"), undefined);
    assert.ok(await js(`state.emails.every(row => row.searchPreview.text.length <= 146
      && !Object.hasOwn(row, "htmlBody") && !Object.hasOwn(row, "textBody"))`));
    assert.equal(await js('state.emails.find(row => row.id === "preview-header").hasBody'), false);
    assert.equal(await js('state.emails.find(row => row.id === "preview-partial").bodyComplete'), false);
    assert.ok(calls.slice(start).every(call => !["mail:openEmail", "mail:readCachedBody"].includes(call.channel)));

    assert.ok(await js(`state.prefs.compactList = true; renderList();
      document.querySelector('[data-email-id="preview-body"] .search-match-preview').offsetWidth > 0`));
    await js('$("search-match-previews").click()');
    await until('!state.listLoading && !document.querySelector(".search-match-preview")');
    assert.equal(calls.at(-1).params.includeSearchPreview, undefined);
    await js('$("search-match-previews").click()');
    await until('!state.listLoading && document.querySelector(".search-match-preview")');
    assert.equal(calls.at(-1).params.includeSearchPreview, true);
    await js(`state.prefs.compactList = false; renderList();
      document.querySelector('[data-email-id="preview-body"] button.message').click()`);
    await until('state.email?.id === "preview-body"');
    assert.equal(await js("state.email.textBody"), searchableBody);
    assert.equal(await js(`(() => {
      const { accountId, id: emailId, bodyEpoch } = state.email;
      return call("mail:readCachedBody", { accountId, emailId, bodyEpoch }).then(data => data.email.textBody);
    })()`), searchableBody);
    assert.ok(calls.slice(start).some(call => call.channel === "mail:openEmail" && call.params.emailId === "preview-body"));

    await search("side entrance");
    await ready(1);
    assert.deepEqual(await ids(), ["preview-subject"]);
    assert.match(await snippet("preview-subject"), /^Body match \(cached excerpt\): .*side entrance/);
    await js('$("search-query").value = ""; $("search-query").dispatchEvent(new Event("input"))');
    await ready(6);
    assert.equal(await js("state.query"), "");
    assert.equal(await snippet("preview-subject"), "Synthetic snippet");
    assert.ok(await js('state.emails.every(row => !Object.hasOwn(row, "searchPreview"))'));
    await js(`state.prefs.compactList = ${JSON.stringify(compactList)}; renderList()`);
  }

  async function verifySavedSearches() {
    db.applyFolderSync("office", nested, fixture.report([make("new-receipt", 2, "Retrieval needle new receipt")]));
    await change("search-account", "office");
    await until('$("saved-search").selectedOptions[0].text === "October receipts"');
    await js('$("saved-search").dispatchEvent(new KeyboardEvent("keydown", {key:"Enter", bubbles:true}))');
    await ready(2);
    assert.deepEqual(await ids(), ["new-receipt", "office-receipt"]);
    assert.match(await location("new-receipt"), /office@fixture.invalid.*Client projects › Receipts/);
    assert.equal(calls.at(-1).params.folderId, nested);
    assert.equal(calls.at(-1).params.dateFrom, "2026-10-26");

    await js('state.accounts.find(row => row.id === "office").folders.more = state.accounts.find(row => row.id === "office").folders.more.filter(folder => folder.id !== "Projects/Receipts")');
    const before = calls.length;
    await click("saved-search-run");
    await until('$("retrieval-status").textContent.includes("unavailable")');
    assert.equal(calls.length, before);
    assert.equal(await js('$("search-folder").value'), nested);
    assert.equal(await js('$("search-folder").disabled'), false);
    await change("search-folder", "");
    await js('$("search-form").requestSubmit()');
    await until('!state.listLoading && state.query === "retrieval needle" && !state.searchFolderId');
    assert.equal(calls.at(-1).params.accountId, "office");
    assert.equal(calls.at(-1).params.folderId, undefined);
    await js("showFeatures()");
    assert.match(await js('$("features-catalog").textContent'), /Find downloaded mail and its folder/);
    assert.match(await js('$("features-catalog").textContent'), /An indexed result can show one short excerpt/);
    assert.deepEqual(outbound, []);
    console.log("mail-retrieval-electron-ok: indexed match previews, canonical file counts, folder paths, cached reveal, saved-search rerun and no outbound calls");
  }
}

app.whenReady().then(run).catch(error => {
  console.error(error.stack || error);
  process.exitCode = 1;
}).finally(async () => {
  for (const win of BrowserWindow.getAllWindows()) win.destroy();
  await db.close();
  if (!phase) fs.rmSync(temp, { recursive: true, force: true });
  app.exit(process.exitCode || 0);
});
