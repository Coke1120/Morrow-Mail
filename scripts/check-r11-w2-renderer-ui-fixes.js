// Regression checks for R10 Wave 2 + R11-S3 renderer UI fixes (12 bugs):
// 1. Reply All comma-separated header split & context.seed alignment
// 2. remoteImageSrcs parity with mail-html-sanitizer (HTML comments, blocked tags, multiline URLs)
// 3. Main window Reader & Drafts list sync after standalone Compose draft edit/send
// 4. ?role=compose and modal <dialog> block Cmd/Ctrl+, and Cmd/Ctrl+N
// 5. ?role=reader and All Accounts / Search load/cache per-account providerFolders
// 6. Stale filterSelection pruning after external deletion & Cmd/Ctrl+A vs #select-visible parity
// 7. Sidebar folder context menu protocol distinction (gmail_api / graph vs imap)
// 8. mail:notificationClicked closes non-destructive modal dialogs & formats non-Inbox folder names
// 9. Trash view disables #selection-trash, Reader delete button & Delete/Backspace shortcut
// 10. requestUndoRemoval pauses/re-arms readUndoTimer cleanly
// 11. Focusing #select-visible allows Escape/Cmd+A & blurred .reader-find closes on Escape before selection clear
// 12. Folder switch / modal open closes #organize-menu & Shift+F10 inside #reader .body links opens menu
//
// Run offline JSDOM checks: node scripts/check-r11-w2-renderer-ui-fixes.js
// Run live Headless Chrome CDP checks: node scripts/check-r11-w2-renderer-ui-fixes.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function contentTypeFor(filePath) {
  if (filePath.endsWith(".js") || filePath.endsWith(".mjs")) return "text/javascript; charset=utf-8";
  if (filePath.endsWith(".css")) return "text/css; charset=utf-8";
  if (filePath.endsWith(".html")) return "text/html; charset=utf-8";
  if (filePath.endsWith(".json")) return "application/json; charset=utf-8";
  if (filePath.endsWith(".svg")) return "image/svg+xml";
  if (filePath.endsWith(".png")) return "image/png";
  if (filePath.endsWith(".ttf")) return "font/ttf";
  return "application/octet-stream";
}

function loadAppJsWithoutAutoBoot() {
  return fs
    .readFileSync(path.join(root, "renderer", "app.js"), "utf8")
    .replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
}

function bootJsdomHarness({ url = "https://fixture.invalid/", withHighlightShim = false, configureWindow = null } = {}) {
  const html = fs.readFileSync(path.join(root, "renderer", "index.html"), "utf8");
  const dom = new JSDOM(html, { url, runScripts: "outside-only", pretendToBeVisual: true });
  const { window } = dom;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.HTMLElement.prototype.getClientRects = function () {
    return [{ left: 0, top: 0, right: 120, bottom: 20, width: 120, height: 20 }];
  };
  window.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} };
  window.requestAnimationFrame = (fn) => { fn(); return 1; };
  window.cancelAnimationFrame = () => {};
  if (!window.HTMLDialogElement.prototype.showModal) {
    window.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    window.HTMLDialogElement.prototype.close = function () {
      this.open = false;
      this.dispatchEvent(new window.Event("close"));
    };
  }
  if (withHighlightShim) {
    class Highlight {
      constructor(...ranges) { this.items = new Set(ranges); }
      add(range) { this.items.add(range); }
      get size() { return this.items.size; }
      [Symbol.iterator]() { return this.items.values(); }
    }
    window.Highlight = Highlight;
    window.CSS = { highlights: new Map() };
  }
  const ctx = dom.getInternalVMContext();
  window.morrowComposePolicy = require(path.join(root, "shared", "compose-policy"));
  window.morrowMailContextOwner = require(path.join(root, "shared", "mail-context-owner"));
  if (typeof configureWindow === "function") configureWindow(window);
  for (const script of ["mail-html-sanitizer", "compose-format", "reader-find"]) {
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", `${script}.js`), "utf8"), ctx);
  }
  vm.runInContext(loadAppJsWithoutAutoBoot(), ctx);
  vm.runInContext("if (typeof refreshMailVacation === 'function') refreshMailVacation = async () => {};", ctx);
  return {
    dom,
    window,
    document: window.document,
    run: (code) => vm.runInContext(code, ctx),
  };
}

function extractRemoteImageSrcsBare() {
  const appJs = fs.readFileSync(path.join(root, "renderer", "app.js"), "utf8");
  const marker = "function remoteImageSrcs(";
  const start = appJs.indexOf(marker);
  assert.ok(start >= 0);
  const bodyStart = appJs.indexOf("{", start);
  let depth = 0;
  let i = bodyStart;
  for (; i < appJs.length; i++) {
    if (appJs[i] === "{") depth++;
    else if (appJs[i] === "}" && --depth === 0) { i++; break; }
  }
  const fnSrc = appJs.slice(start, i);
  const fn = vm.runInNewContext(`(${fnSrc})`, {});
  return (s) => JSON.parse(JSON.stringify(fn(s)));
}

async function testBug1ReplyAllAndSeed() {
  const h = bootJsdomHarness({ url: "https://fixture.invalid/?role=compose" });
  try {
    h.run(`
      const parsed = addressRows([
        'Alice <alice@example.com>, "Doe, Jane" <jane@example.com>',
        '"Spoof <fake@bad.test>" <real@example.com>, bob@example.com',
      ]);
      globalThis.__parsed = parsed;
      globalThis.__parties = replyParties({
        from: 'Alice <alice@example.com>',
        to: 'me@example.com, "Smith, Tim" <tim@example.com>, Bob <bob@example.com>',
        cc: 'BOB@example.com, carol@example.com',
      }, 'me@example.com, alias@example.com', true);
    `);
    const parsed = JSON.parse(h.run("JSON.stringify(__parsed)"));
    assert.deepEqual(parsed.map((r) => r.addr), [
      "alice@example.com",
      "jane@example.com",
      "real@example.com",
      "bob@example.com",
    ]);
    const parties = JSON.parse(h.run("JSON.stringify(__parties)"));
    assert.equal(parties.to, "Alice <alice@example.com>");
    assert.equal(parties.cc, '"Smith, Tim" <tim@example.com>, Bob <bob@example.com>, carol@example.com');

    // Verify initializeComposeIdentity prefers context.seed and feeds captureReply.
    const captured = await h.run(`(async () => {
      state.accounts = [{ id: "a1", email: "me@example.com", platform: "imap", bodyEpoch: 1 }];
      call = async (ch) => {
        if (ch === "mail:getComposeContext") {
          return {
            fromAddress: "me@example.com",
            fromDisplayName: "Me",
            selfAddresses: ["me@example.com"],
            sendAs: [{ email: "me@example.com", displayName: "Me" }],
            replyTo: ["reply@example.com"],
            seed: { to: "Seeded Author <seed@example.com>", cc: "Peer <peer@example.com>" },
            settings: {},
          };
        }
        return {};
      };
      let capturedParties = null;
      window.morrowComposeRecipientReview = {
        captureReply: (_scope, p) => { capturedParties = p; },
        reset() {},
      };
      const fields = {
        kind: "all",
        accountId: "a1",
        sourceMessageId: "m1",
        quoteEmail: {
          id: "m1",
          accountId: "a1",
          bodyEpoch: 1,
          from: "Stale <stale@example.com>",
          to: "me@example.com, old@example.com",
          cc: "",
        },
      };
      state.composeSession = 1;
      state.composeInputVersions = { to: 0, cc: 0, bcc: 0 };
      state.composeMeta = { accountId: "a1", fromAddress: "", fromDisplayName: "", sourceMessageId: "m1" };
      await initializeComposeIdentity(fields);
      return {
        to: document.getElementById("compose-to").value,
        cc: document.getElementById("compose-cc").value,
        capturedParties,
      };
    })()`);
    assert.equal(captured.to, "Seeded Author <seed@example.com>");
    assert.equal(captured.cc, "Peer <peer@example.com>");
    assert.deepEqual(JSON.parse(JSON.stringify(captured.capturedParties)), {
      to: "Seeded Author <seed@example.com>",
      cc: "Peer <peer@example.com>",
    });
  } finally {
    h.dom.window.close();
  }
}

async function testBug2RemoteImageSrcs() {
  const bareFn = extractRemoteImageSrcsBare();
  const h = bootJsdomHarness();
  try {
    for (const runCheck of [bareFn, (s) => JSON.parse(h.run(`JSON.stringify(remoteImageSrcs(${JSON.stringify(s)}))`))]) {
      assert.deepEqual(runCheck('<!-- <img src="https://tracker.invalid/px.png"> --><p>Hello</p>'), []);
      assert.deepEqual(runCheck('<script><img src="https://evil.invalid/x.png"></script><noscript><img src="https://ns.invalid/y.png"></noscript>'), []);
      assert.deepEqual(
        runCheck('<p>Hi</p><img alt="Hero" src="https://cdn.example/img/\nhero.png?a=1">'),
        [{ src: "https://cdn.example/img/hero.png?a=1", alt: "Hero" }]
      );
      assert.deepEqual(
        runCheck('<style>\n/* url(https://comment.invalid/c.png) */\n.box { background-image: url("https://cdn.example/bg.png"); }\n</style>'),
        [{ src: "https://cdn.example/bg.png", alt: "" }]
      );
    }

    // Verify rendered reader UI agrees with remoteImageSrcs
    h.run(`
      state.accounts = [{ id: "a1", email: "me@example.com", platform: "imap", bodyEpoch: 1, folders: [{ id: "INBOX", name: "Inbox" }] }];
      state.accountId = "a1";
      state.folderId = "INBOX";
      state.prefs.images = false;
      state.remoteAllowed = {};
    `);
    const commentedBanner = h.run(`(() => {
      const box = document.createElement("div");
      const msg = { id: "e1", accountId: "a1", htmlBody: '<!-- <img src="https://tracker.invalid/px.png"> --><p>Clean</p>', textBody: "Clean" };
      renderRemoteGate(box, msg);
      renderBody(box, msg);
      return box.textContent;
    })()`);
    assert.ok(!/remote image/i.test(commentedBanner), "commented img must not trigger remote image gate");

    const multilineButton = h.run(`(() => {
      const box = document.createElement("div");
      const msg = { id: "e2", accountId: "a1", htmlBody: '<img alt="Logo" src="https://cdn.example/logo/\\nmain.png"><p>Body</p>', textBody: "Body" };
      renderRemoteGate(box, msg);
      renderBody(box, msg);
      const btn = [...box.querySelectorAll("button")].find(b => /load remote/i.test(b.textContent));
      return btn ? btn.textContent : "";
    })()`);
    assert.match(multilineButton, /load remote/i);
  } finally {
    h.dom.window.close();
  }
}

async function testBug3DraftSyncAcrossWindows() {
  const h = bootJsdomHarness();
  try {
    h.run(`
      state.view = "mail";
      state.accounts = [{
        id: "a1", email: "me@example.com", platform: "imap", bodyEpoch: 1,
        folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", total: 1 }, { id: "Drafts", name: "Drafts", wellKnownName: "drafts", total: 1 }], more: [] },
      }];
      state.accountId = "a1";
      state.folderId = "Drafts";
      state.listScope = "a1|Drafts||";
      globalThis.__draftStore = new Map([
        ["d1", { id: "d1", accountId: "a1", folderId: "Drafts", isDraft: true, subject: "V1", htmlBody: "<p>First body</p>", textBody: "First body", to: ["bob@example.com"], bodyEpoch: 1, bodyVersion: 1 }],
      ]);
      globalThis.__listCount = 0;
      call = async (ch, p) => {
        if (ch === "mail:listFromCache") {
          globalThis.__listCount += 1;
          const rows = [...globalThis.__draftStore.values()];
          return { emails: rows, total: rows.length, initialSyncDone: true };
        }
        if (ch === "mail:openEmail") {
          const email = globalThis.__draftStore.get(p.emailId);
          return email ? { email: { ...email } } : { email: null };
        }
        if (ch === "mail:listSnoozed") return [];
        if (ch === "mail:listProviderFolders") return { api: false, reason: "unsupported", folders: [] };
        return {};
      };
    `);
    await h.run("loadList()");
    await h.run("openMessage('d1', false)");
    assert.match(h.document.getElementById("reader").textContent, /First body/);

    // Standalone Compose updates draft d1 -> emits mail:emailsUpdated
    h.run(`
      globalThis.__draftStore.set("d1", {
        id: "d1", accountId: "a1", folderId: "Drafts", isDraft: true,
        subject: "V2 Edited", htmlBody: "<p>Edited in standalone compose</p>", textBody: "Edited in standalone compose",
        to: ["bob@example.com"], bodyEpoch: 1, bodyVersion: 2,
      });
      onEmailsUpdated({ accountId: "a1", folderId: "Drafts" });
    `);
    await new Promise((r) => setTimeout(r, 220));
    assert.match(h.document.getElementById("reader").textContent, /Edited in standalone compose/);
    assert.equal(h.run("state.emails[0].subject"), "V2 Edited");

    // Standalone Compose sends draft d1 -> cleanup_submitted_draft deletes draft without changing folders.total and emits ONLY mail:accountsUpdated
    h.run(`
      globalThis.__draftStore.delete("d1");
      onAccountsUpdated({
        source: "server",
        accounts: JSON.parse(JSON.stringify(state.accounts)),
      });
    `);
    await new Promise((r) => setTimeout(r, 220));
    assert.equal(h.run("state.email"), null);
    assert.equal(h.run("state.emails.length"), 0);
    assert.doesNotMatch(h.document.getElementById("reader").textContent, /Edited in standalone compose/);

    // Ordinary INBOX accountsUpdated with unchanged folder counts still avoids unnecessary list reloads
    h.run(`
      state.folderId = "INBOX";
      state.listScope = "a1|INBOX||";
      state.emails = [{ id: "m1", accountId: "a1", folderId: "INBOX", isDraft: false, subject: "Normal" }];
      state.email = { id: "m1", accountId: "a1", folderId: "INBOX", isDraft: false, textBody: "Body" };
      mailAccountKey = accountFolderKey(state.accounts[0]);
      globalThis.__listCount = 0;
    `);
    await h.run("loadAccounts(undefined, state.accounts)");
    assert.equal(h.run("__listCount"), 0);
  } finally {
    h.dom.window.close();
  }
}

async function testBug4ComposeAndDialogShortcuts() {
  const hCompose = bootJsdomHarness({ url: "https://fixture.invalid/?role=compose" });
  try {
    hCompose.run(`
      globalThis.__clicks = [];
      document.getElementById("compose-open").click = () => __clicks.push("compose-open");
      document.getElementById("settings-open").click = () => __clicks.push("settings-open");
      document.getElementById("compose-save").click = () => __clicks.push("compose-save");
      document.getElementById("compose").showModal();
    `);
    const blockedRes = hCompose.run(`(() => {
      const evComma = new KeyboardEvent("keydown", { key: ",", metaKey: true, bubbles: true, cancelable: true });
      const evNew = new KeyboardEvent("keydown", { key: "n", ctrlKey: true, bubbles: true, cancelable: true });
      onMailShortcut(evComma);
      onMailShortcut(evNew);
      const evSave = new KeyboardEvent("keydown", { key: "s", metaKey: true, bubbles: true, cancelable: true });
      onMailShortcut(evSave);
      return {
        commaDefaultPrevented: evComma.defaultPrevented,
        newDefaultPrevented: evNew.defaultPrevented,
        saveDefaultPrevented: evSave.defaultPrevented,
        clicks: __clicks,
        ctxComma: mailShortcut({ key: ",", metaKey: true }, mailShortcutContext({})),
        ctxNew: mailShortcut({ key: "n", ctrlKey: true }, mailShortcutContext({})),
      };
    })()`);
    assert.equal(blockedRes.commaDefaultPrevented, false);
    assert.equal(blockedRes.newDefaultPrevented, false);
    assert.equal(blockedRes.ctxComma, "");
    assert.equal(blockedRes.ctxNew, "");
    assert.equal(blockedRes.saveDefaultPrevented, true);
    assert.deepEqual(JSON.parse(JSON.stringify(blockedRes.clicks)), ["compose-save"]);
  } finally {
    hCompose.dom.window.close();
  }

  const hMain = bootJsdomHarness();
  try {
    const dialogBlocked = hMain.run(`(() => {
      globalThis.__mainClicks = [];
      document.getElementById("compose-open").click = () => __mainClicks.push("compose-open");
      document.getElementById("settings-open").click = () => __mainClicks.push("settings-open");
      state.view = "mail";
      document.getElementById("about-dialog").showModal();
      const evComma = new KeyboardEvent("keydown", { key: ",", metaKey: true, bubbles: true, cancelable: true });
      const evNew = new KeyboardEvent("keydown", { key: "n", metaKey: true, bubbles: true, cancelable: true });
      onMailShortcut(evComma);
      onMailShortcut(evNew);
      document.getElementById("about-dialog").close();
      return {
        commaPrevented: evComma.defaultPrevented,
        newPrevented: evNew.defaultPrevented,
        clicks: __mainClicks,
        withTypingNoDialog: mailShortcut({ key: ",", metaKey: true }, { typing: true }),
      };
    })()`);
    assert.equal(dialogBlocked.commaPrevented, false);
    assert.equal(dialogBlocked.newPrevented, false);
    assert.deepEqual(JSON.parse(JSON.stringify(dialogBlocked.clicks)), []);
    assert.equal(dialogBlocked.withTypingNoDialog, "settings");
  } finally {
    hMain.dom.window.close();
  }
}

async function testBug5ReaderWindowAndAggregateProviderFolders() {
  // Reader window Gmail & Outlook providerFolders boot
  for (const kind of ["gmail", "outlook"]) {
    const account = kind === "gmail"
      ? { id: "g1", email: "g@gmail.test", platform: "imap", profile: "gmail", imapSmtpProfile: "gmail", mailTransport: "gmail_api", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } }
      : { id: "o1", email: "o@outlook.test", platform: "imap", profile: "outlook", imapSmtpProfile: "outlook", mailTransport: "graph", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } };
    const providerPayload = kind === "gmail"
      ? { api: true, source: "gmail", provider: "google", accountId: "g1", folders: [{ id: "Label_Work", name: "Work", label: "Work", editable: true }] }
      : { api: true, source: "graph", provider: "microsoft", accountId: "o1", folders: [{ id: "OutFolder_1", name: "Finance", editable: true, isSystem: false }] };
    const readerCalls = [];
    const h = bootJsdomHarness({
      url: "https://fixture.invalid/?role=reader",
      configureWindow(win) {
        win.morrow = {
          invoke: async (channel, payload) => {
            readerCalls.push([channel, payload]);
            if (channel === "config:getTheme") return "light";
            if (channel === "morrow:configGetAccent") return "#193C34";
            if (channel === "morrow:configGetAutoLoadRemoteImages") return false;
            if (channel === "morrow:configGetTranslateTargetLanguage") return "en";
            if (channel === "morrow:configGetTimeFormat" || channel === "morrow:configGetDateFormat") return "system";
            if (channel === "morrow:configGetConversationViewEnabled" || channel === "morrow:configGetSnoozeEffective") return true;
            if (channel === "mail:listAccounts") return { success: true, data: [account] };
            if (channel === "mail:openEmail") {
              return {
                success: true,
                data: {
                  email: {
                    id: "m1", accountId: account.id, folderId: "INBOX",
                    subject: "Subject", from: "a@example.com", to: [account.email],
                    labelIds: kind === "gmail" ? ["Label_Work"] : undefined,
                    textBody: "Body", bodyEpoch: 1, bodyComplete: true, unread: false,
                  },
                },
              };
            }
            if (channel === "mail:listProviderFolders") return { success: true, data: providerPayload };
            return { success: true, data: {} };
          },
          pullReaderSeed: async () => ({ accountId: account.id, messageId: "m1", keepUnread: true }),
          on() {},
        };
      },
    });
    try {
      await h.run("bootReaderWindow()");
      assert.ok(readerCalls.some(([ch]) => ch === "mail:listProviderFolders"), "Reader boot must call mail:listProviderFolders");
      const readerText = h.document.getElementById("reader").textContent;
      assert.ok(h.run("providerPayloadFor(state.accounts[0]).api === true"));
      h.run("openOrganizeMenu(state.email, 20, 20, undefined, { reader: true })");
      const menuLabels = [...h.document.querySelectorAll("#organize-menu button")].map((b) => ({
        text: b.textContent,
        disabled: b.disabled,
      }));
      if (kind === "gmail") {
        assert.ok(h.document.querySelector('#reader [data-action="labels"]'), "Reader Gmail must render Labels toolbar button");
        const labelsItem = menuLabels.find((x) => x.text === "Labels…");
        assert.ok(labelsItem && !labelsItem.disabled, "Reader Gmail Labels… must be enabled");
      } else {
        assert.ok(h.document.querySelector('#reader [data-action="move-outlook"]'), "Reader Outlook must render Move in Outlook button");
        const outlookMove = menuLabels.find((x) => x.text === "Move in Outlook…");
        assert.ok(outlookMove && !outlookMove.disabled, "Reader Outlook Move in Outlook… must be enabled");
      }
    } finally {
      h.dom.window.close();
    }
  }

  // Main shell All Accounts & Search multi-account providerFolders caching
  const hMain = bootJsdomHarness();
  try {
    await hMain.run(`(async () => {
      state.view = "mail";
      state.allInbox = true;
      state.allInboxFolder = "inbox";
      state.accounts = [
        { id: "imap1", email: "i@imap.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }], more: [] } },
        { id: "g1", email: "g@gmail.test", platform: "imap", profile: "gmail", imapSmtpProfile: "gmail", mailTransport: "gmail_api", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }], more: [] } },
        { id: "o1", email: "o@outlook.test", platform: "imap", profile: "outlook", imapSmtpProfile: "outlook", mailTransport: "graph", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }], more: [] } },
      ];
      state.accountId = "imap1";
      state.folderId = "INBOX";
      state.providerFolders = null;
      wireSelection();
      call = async (ch, p) => {
        if (ch === "mail:listFromCache") {
          return {
            emails: [
              { id: "mg", accountId: "g1", folderId: "INBOX", subject: "G Mail", textBody: "G", hasBody: true, bodyComplete: true, bodyEpoch: 1 },
              { id: "mo", accountId: "o1", folderId: "INBOX", subject: "O Mail", textBody: "O", hasBody: true, bodyComplete: true, bodyEpoch: 1 },
            ],
            total: 2,
            initialSyncDone: true,
          };
        }
        if (ch === "mail:listProviderFolders") {
          if (p.accountId === "g1") return { api: true, source: "gmail", provider: "google", folders: [{ id: "L1", name: "Urgent", editable: true }] };
          if (p.accountId === "o1") return { api: true, source: "graph", provider: "microsoft", folders: [{ id: "OF1", name: "ArchiveBox", editable: true }] };
        }
        if (ch === "mail:openEmail") {
          const email = state.emails.find(x => x.id === p.emailId);
          return { email };
        }
        return {};
      };
      await loadList();
      await Promise.resolve();
      await new Promise(r => setTimeout(r, 20));
    })()`);
    hMain.run("openOrganizeMenu(state.emails[0], 10, 10)");
    assert.ok([...hMain.document.querySelectorAll("#organize-menu button")].some((b) => b.textContent === "Labels…" && !b.disabled));
    hMain.run("openOrganizeMenu(state.emails[1], 10, 10)");
    assert.ok([...hMain.document.querySelectorAll("#organize-menu button")].some((b) => b.textContent === "Move in Outlook…" && !b.disabled));

    // Also Search mode switches selection to Gmail row & Selection Bar unhides #selection-labels
    hMain.run("commitSelection({ ids: ['mg'], anchor: 'mg' })");
    assert.equal(hMain.document.getElementById("selection-labels").hidden, false);
    hMain.run("commitSelection({ ids: ['mo'], anchor: 'mo' })");
    assert.equal(hMain.document.getElementById("selection-outlook").hidden, false);
  } finally {
    hMain.dom.window.close();
  }
}

async function testBug6FilterSelectionAndSelectAllParity() {
  const h = bootJsdomHarness();
  try {
    h.run(`
      state.view = "mail";
      state.accounts = [{ id: "a1", email: "me@example.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }], more: [] } }];
      state.accountId = "a1";
      state.folderId = "INBOX";
      state.listScope = "a1|INBOX||";
      globalThis.__store = [
        { id: "m1", accountId: "a1", folderId: "INBOX", subject: "Alpha", bodyEpoch: 1 },
        { id: "m2", accountId: "a1", folderId: "INBOX", subject: "Beta Secret", bodyEpoch: 1 },
        { id: "m3", accountId: "a1", folderId: "INBOX", subject: "Gamma", bodyEpoch: 1 },
      ];
      call = async (ch, p) => {
        if (ch === "mail:listFromCache") {
          const q = String(p.filterQuery || "").toLowerCase();
          const filtered = q ? __store.filter(x => x.subject.toLowerCase().includes(q)) : __store.slice();
          return { emails: filtered, total: filtered.length, initialSyncDone: true };
        }
        return {};
      };
      wireSelection();
    `);
    await h.run("loadList()");
    // Select m1 while unfiltered, then filter to "Beta" (m1 hidden in filterSelection), test Cmd+A vs #select-visible
    h.run("commitSelection({ ids: ['m1'], anchor: 'm1' }); listFilterEditPending = true; document.getElementById('list-filter').value = 'Beta';");
    await h.run("loadList()");
    // Test Cmd/Ctrl+A
    h.run(`onSelectionKey(new KeyboardEvent('keydown', { key: 'a', ctrlKey: true, bubbles: true, cancelable: true }))`);
    const afterCmdA = JSON.parse(h.run("JSON.stringify(state.selectedIds)"));
    // Reset to only m1 hidden and toggle #select-visible checked
    h.run(`(() => { commitSelection({ ids: ['m1'], anchor: 'm1' }); const box = document.getElementById('select-visible'); box.checked = true; box.dispatchEvent(new Event('change')); })()`);
    const afterCheckbox = JSON.parse(h.run("JSON.stringify(state.selectedIds)"));
    assert.deepEqual(afterCmdA, ["m2", "m1"]);
    assert.deepEqual(afterCheckbox, ["m2", "m1"], "Cmd+A and #select-visible must agree on hidden selections");

    // Unchecking #select-visible drops visible m2 while preserving hidden m1
    h.run(`(() => { const box = document.getElementById('select-visible'); box.checked = false; box.dispatchEvent(new Event('change')); })()`);
    assert.deepEqual(JSON.parse(h.run("JSON.stringify(state.selectedIds)")), ["m1"]);

    // Now test Bug #6 part 1: select m2 into filterSelection via filter, clear filter, delete m2 externally, reload unfiltered -> ghost ID m2 cleared!
    h.run(`commitSelection({ ids: ['m2'], anchor: 'm2' }); listFilterEditPending = true; document.getElementById('list-filter').value = '';`);
    await h.run("loadList()");
    h.run(`filterSelection.set('m2', __store[1]); __store = __store.filter(x => x.id !== 'm2');`);
    await h.run("loadList()");
    assert.deepEqual(JSON.parse(h.run("JSON.stringify(state.selectedIds)")), []);
    assert.equal(h.run("filterSelection.has('m2')"), false);
  } finally {
    h.dom.window.close();
  }
}

async function testBug7SidebarFolderProtocol() {
  const h = bootJsdomHarness();
  try {
    h.run(`
      state.accounts = [
        {
          id: "gm1", email: "gm@gmail.test", platform: "imap", profile: "gmail", imapSmtpProfile: "gmail", mailTransport: "gmail_api", authKind: "oauth2", bodyEpoch: 1,
          folders: {
            primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }],
            more: [{ id: "Label_Proj", providerId: "Label_Proj", name: "Projects", editable: true }],
          },
        },
        {
          id: "o1", email: "o@outlook.test", platform: "imap", profile: "outlook", imapSmtpProfile: "outlook", mailTransport: "graph", authKind: "oauth2", bodyEpoch: 1,
          folders: {
            primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }],
            more: [{ id: "OF_Cust", providerId: "OF_Cust", name: "Clients", editable: true }],
          },
        },
        {
          id: "imap1", email: "im@custom.test", platform: "imap", mailTransport: "imap", bodyEpoch: 1,
          folders: {
            primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }],
            more: [{ id: "Archive/Custom", name: "Archive/Custom" }],
          },
        },
      ];
      state.accountId = "gm1";
      state.prefs.outlookOpen = true;
      state.providerFolders = {
        accountId: "gm1",
        api: true,
        folders: [{ id: "Label_Proj", name: "Projects", label: "Projects", editable: true }],
      };
      providerFoldersByAccount.set("o1", {
        key: accountFolderKey(state.accounts[1]),
        payload: { accountId: "o1", api: true, folders: [{ id: "OF_Cust", name: "Clients", editable: true }] },
      });
      renderAccounts();
    `);
    // Right click custom Gmail label in sidebar -> opens relocate picker with kind="gmail" (NOT "imap")
    h.run(`(() => {
      const btn = document.querySelector('button.folder[data-account-id="gm1"][data-folder-id="Label_Proj"]');
      btn.closest('.folder-line').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 25, clientY: 25 }));
      const moveItem = [...document.querySelectorAll('#organize-menu button')].find(b => b.textContent === 'Move…');
      moveItem.click();
    })()`);
    assert.equal(h.run("moveSession.kind"), "gmail");
    assert.equal(h.run("moveSession.accountId"), "gm1");
    h.run("closeMovePicker()");

    // Shift+F10 on Outlook Graph custom sidebar folder -> opens relocate picker with kind="outlook"
    h.run(`(() => {
      const btn = document.querySelector('button.folder[data-account-id="o1"][data-folder-id="OF_Cust"]');
      btn.dispatchEvent(new KeyboardEvent('keydown', { key: 'F10', shiftKey: true, bubbles: true, cancelable: true }));
      const moveItem = [...document.querySelectorAll('#organize-menu button')].find(b => b.textContent === 'Move…');
      moveItem.click();
    })()`);
    assert.equal(h.run("moveSession.kind"), "outlook");
    assert.equal(h.run("moveSession.accountId"), "o1");
    h.run("closeMovePicker()");

    // Calling openImapFolderMenu on gmail_api or graph safely redirects without IMAP move
    h.run("openImapFolderMenu(state.accounts[0].folders.more[0], state.accounts[0], 10, 10)");
    assert.equal(h.document.getElementById("organize-menu").getAttribute("aria-label"), "Label");

    // Standard IMAP custom folder still opens IMAP move
    h.run(`(() => {
      const btn = document.querySelector('button.folder[data-account-id="imap1"][data-folder-id="Archive/Custom"]');
      btn.closest('.folder-line').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 25, clientY: 25 }));
      const moveItem = [...document.querySelectorAll('#organize-menu button')].find(b => b.textContent === 'Move…');
      moveItem.click();
    })()`);
    assert.equal(h.run("moveSession.kind"), "imap");
    h.run("closeMovePicker()");
  } finally {
    h.dom.window.close();
  }
}

async function testBug8NotificationClickDialogAndFolderLabel() {
  const h = bootJsdomHarness();
  try {
    let target = { accountId: "a1", folderId: "Orders", messageId: null };
    h.run(`
      state.accounts = [{
        id: "a1", email: "me@example.test", platform: "imap", bodyEpoch: 1,
        folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }, { id: "Orders", name: "Orders" }], more: [] },
      }];
      notificationShellReady = true;
      showMail = () => { state.view = "mail"; };
      selectFolder = async (accountId, folderId) => { state.accountId = accountId; state.folderId = folderId; };
      openMessage = async () => {};
      globalThis.__statuses = [];
      showStatus = (text) => __statuses.push(text);
    `);
    h.run(`call = async (ch) => ch === "mail:takeNotificationTarget" ? globalThis.__notifTarget : {};`);
    h.run(`globalThis.__notifTarget = ${JSON.stringify(target)}; document.getElementById("settings").showModal();`);
    await h.run("onMailNotificationClick()");
    assert.equal(h.document.getElementById("settings").open, false, "#settings modal must close on notification click");
    const status = h.run("__statuses.at(-1)");
    assert.equal(status, "That message is no longer available. Orders is open.");
    assert.ok(!/Inbox/i.test(status));

    // Destructive modal like #compose is not force-closed silently
    h.run(`document.getElementById("compose").showModal(); globalThis.__notifTarget = { accountId: "a1", folderId: "INBOX", messageId: null };`);
    await h.run("onMailNotificationClick()");
    assert.equal(h.document.getElementById("compose").open, true);
    assert.equal(h.run("__statuses.at(-1)"), "That message is no longer available. Its Inbox is open.");
  } finally {
    h.dom.window.close();
  }
}

async function testBug9TrashDisabled() {
  const h = bootJsdomHarness();
  try {
    h.run(`
      state.view = "mail";
      state.accounts = [{
        id: "a1", email: "me@example.test", platform: "imap", bodyEpoch: 1,
        folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }, { id: "Trash", wellKnownName: "deleteditems", name: "Trash" }], more: [] },
      }];
      state.accountId = "a1";
      state.folderId = "Trash";
      state.emails = [
        { id: "t1", accountId: "a1", folderId: "Trash", subject: "Already Trashed", bodyEpoch: 1 },
      ];
      state.email = state.emails[0];
      globalThis.__trashCalls = [];
      call = async (ch, p) => { __trashCalls.push([ch, p]); return {}; };
      wireSelection();
      commitSelection({ ids: ["t1"], anchor: "t1" });
      renderReader(false);
    `);
    assert.equal(h.document.getElementById("selection-trash").disabled, true);
    assert.equal(h.document.querySelector('#reader [data-action="trash"]').disabled, true);
    assert.equal(h.run("mailShortcut({ key: 'Delete' }, mailShortcutContext({}))"), "");
    assert.equal(h.run("mailShortcut({ key: 'Backspace' }, mailShortcutContext({}))"), "");
    h.run(`
      onMailShortcut(new KeyboardEvent("keydown", { key: "Delete", bubbles: true, cancelable: true }));
      commitSelection({ ids: [], anchor: "" });
      onMailShortcut(new KeyboardEvent("keydown", { key: "Backspace", bubbles: true, cancelable: true }));
    `);
    assert.equal(h.document.getElementById("confirm").open, false);
    assert.deepEqual(JSON.parse(h.run("JSON.stringify(__trashCalls)")), []);

    // Switch back to INBOX -> enabled again
    h.run(`
      state.folderId = "INBOX";
      state.emails = [{ id: "m1", accountId: "a1", folderId: "INBOX", subject: "Keep", bodyEpoch: 1 }];
      state.email = state.emails[0];
      commitSelection({ ids: ["m1"], anchor: "m1" });
      renderReader(false);
    `);
    assert.equal(h.document.getElementById("selection-trash").disabled, false);
    assert.equal(h.document.querySelector('#reader [data-action="trash"]').disabled, false);
    assert.equal(h.run("mailShortcut({ key: 'Delete' }, mailShortcutContext({}))"), "delete");
  } finally {
    h.dom.window.close();
  }
}

async function testBug10ReadUndoPause() {
  const h = bootJsdomHarness();
  try {
    const first = await h.run(`(async () => {
      const origArm = armStatusTimer;
      armStatusTimer = (fn, ms) => origArm(fn, ms === STATUS_SUCCESS_DWELL_MS ? 30 : ms);
      globalThis.__markBatches = [];
      call = async (ch, p) => {
        if (ch === "mail:markReadBatch") {
          __markBatches.push(p);
          return { outcomes: p.items.map(r => ({ id: r.emailId, status: "completed" })), pending: [] };
        }
        return {};
      };
      showReadUndo("Marked read.", [{ emailId: "e1", accountId: "a1", generation: 1 }], "read");
      let resolveConfirm;
      askConfirm = () => new Promise((resolve) => { resolveConfirm = resolve; });
      const pending = requestUndoRemoval();
      await new Promise(r => setTimeout(r, 90)); // Wait well past 30ms dwell timer
      const midKind = undoKind;
      const midLen = readUndoItems ? readUndoItems.length : 0;
      resolveConfirm({ ok: true });
      await pending;
      return { midKind, midLen, batches: __markBatches.length };
    })()`);
    assert.equal(first.midKind, "read");
    assert.equal(first.midLen, 1);
    assert.equal(first.batches, 1);

    // If cancelled, readUndoTimer re-arms and clears after dwell window
    const second = await h.run(`(async () => {
      showReadUndo("Marked read.", [{ emailId: "e2", accountId: "a1", generation: 1 }], "read");
      let resolveConfirm;
      askConfirm = () => new Promise((resolve) => { resolveConfirm = resolve; });
      const pending = requestUndoRemoval();
      await new Promise(r => setTimeout(r, 60));
      resolveConfirm({ ok: false });
      await pending;
      const afterCancelKind = undoKind;
      await new Promise(r => setTimeout(r, 60));
      return { afterCancelKind, afterDwellKind: undoKind };
    })()`);
    assert.equal(second.afterCancelKind, "read");
    assert.equal(second.afterDwellKind, "");
  } finally {
    h.dom.window.close();
  }
}

async function testBug11SelectVisibleAndBlurredReaderFind() {
  const h = bootJsdomHarness({ withHighlightShim: true });
  try {
    h.run(`
      state.view = "mail";
      state.accounts = [{ id: "a1", email: "me@example.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }], more: [] } }];
      state.accountId = "a1";
      state.folderId = "INBOX";
      state.emails = [
        { id: "m1", accountId: "a1", folderId: "INBOX", subject: "One", textBody: "FindNeedle in email", bodyEpoch: 1 },
        { id: "m2", accountId: "a1", folderId: "INBOX", subject: "Two", textBody: "Other", bodyEpoch: 1 },
      ];
      wireSelection();
      renderList();
      document.addEventListener("keydown", onSelectionKey);
    `);
    const selectVisible = h.document.getElementById("select-visible");
    selectVisible.focus();
    // Cmd/Ctrl+A while #select-visible focused selects all visible messages
    h.run(`document.getElementById("select-visible").dispatchEvent(new KeyboardEvent("keydown", { key: "a", ctrlKey: true, bubbles: true, cancelable: true }))`);
    assert.deepEqual(JSON.parse(h.run("JSON.stringify(state.selectedIds)")), ["m1", "m2"]);

    // Escape while #select-visible focused clears selection
    h.run(`document.getElementById("select-visible").dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }))`);
    assert.deepEqual(JSON.parse(h.run("JSON.stringify(state.selectedIds)")), []);

    // Select again, render reader with morrowReaderFind, open find bar, blur it, then Escape -> closes .reader-find FIRST without clearing selection!
    h.run(`
      state.email = state.emails[0];
      renderReader(false);
      commitSelection({ ids: ["m1", "m2"], anchor: "m1" });
      const reader = document.getElementById("reader");
      const findBtn = [...reader.querySelectorAll("button")].find(b => /Find in this email/.test(b.textContent));
      findBtn.click();
    `);
    const findForm = h.document.querySelector("form.reader-find");
    assert.ok(findForm && !findForm.hidden, ".reader-find must open");
    // Blur .reader-find by dispatching Escape from #message-list
    h.document.getElementById("message-list").focus();
    h.run(`document.getElementById("message-list").dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }))`);
    assert.equal(h.document.querySelector("form.reader-find:not([hidden])"), null, "blurred .reader-find must close on Escape");
    assert.deepEqual(JSON.parse(h.run("JSON.stringify(state.selectedIds)")), ["m1", "m2"], "first Escape must not clear selection");

    // Second Escape clears selection now that .reader-find is closed
    h.run(`document.getElementById("message-list").dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }))`);
    assert.deepEqual(JSON.parse(h.run("JSON.stringify(state.selectedIds)")), []);
  } finally {
    h.dom.window.close();
  }
}

async function testBug12OrganizeMenuCloseAndReaderInnerContextKey() {
  const h = bootJsdomHarness();
  try {
    h.run(`
      state.view = "mail";
      state.accounts = [{
        id: "a1", email: "me@example.test", platform: "imap", bodyEpoch: 1,
        folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }, { id: "Sent", wellKnownName: "sentitems", name: "Sent" }], more: [] },
      }];
      state.accountId = "a1";
      state.folderId = "INBOX";
      state.emails = [{
        id: "m1", accountId: "a1", folderId: "INBOX", subject: "Links", from: "sender@example.test",
        htmlBody: '<p>Check <a href="https://example.com/docs" target="_blank" rel="noopener noreferrer">Docs</a> now.</p>',
        bodyEpoch: 1,
      }];
      state.email = state.emails[0];
      renderReader(false);
      document.getElementById("reader").addEventListener("keydown", onReaderContextKey);
      call = async (ch) => ch === "mail:listFromCache" ? { emails: [], total: 0, initialSyncDone: true } : [];
    `);
    // Shift+F10 on inner <a href> inside #reader .body opens #organize-menu
    const innerLink = h.document.querySelector("#reader .body a[href]");
    assert.ok(innerLink, "rendered body must contain inner anchor");
    innerLink.focus();
    h.run(`document.querySelector("#reader .body a[href]").dispatchEvent(new KeyboardEvent("keydown", { key: "F10", shiftKey: true, bubbles: true, cancelable: true }))`);
    assert.equal(h.document.getElementById("organize-menu").hidden, false, "Shift+F10 on inner link in #reader .body must open #organize-menu");

    // Opening modal closes #organize-menu
    h.run(`openDialog("about-dialog")`);
    assert.equal(h.document.getElementById("organize-menu").hidden, true, "openDialog must close #organize-menu");
    h.run(`closeDialog("about-dialog")`);

    // Switching folder closes #organize-menu
    h.run(`document.querySelector("#reader .body a[href]").dispatchEvent(new KeyboardEvent("keydown", { key: "F10", shiftKey: true, bubbles: true, cancelable: true }))`);
    assert.equal(h.document.getElementById("organize-menu").hidden, false);
    await h.run(`selectFolder("a1", "Sent")`);
    assert.equal(h.document.getElementById("organize-menu").hidden, true, "selectFolder must close #organize-menu");

    // Sender-address link outside .body stays ignored
    h.run(`
      const senderLink = document.querySelector("#reader .sender-address");
      if (senderLink) senderLink.dispatchEvent(new KeyboardEvent("keydown", { key: "F10", shiftKey: true, bubbles: true, cancelable: true }));
    `);
    assert.equal(h.document.getElementById("organize-menu").hidden, true);
  } finally {
    h.dom.window.close();
  }
}

async function runOfflineTests() {
  await testBug1ReplyAllAndSeed();
  await testBug2RemoteImageSrcs();
  await testBug3DraftSyncAcrossWindows();
  await testBug4ComposeAndDialogShortcuts();
  await testBug5ReaderWindowAndAggregateProviderFolders();
  await testBug6FilterSelectionAndSelectAllParity();
  await testBug7SidebarFolderProtocol();
  await testBug8NotificationClickDialogAndFolderLabel();
  await testBug9TrashDisabled();
  await testBug10ReadUndoPause();
  await testBug11SelectVisibleAndBlurredReaderFind();
  await testBug12OrganizeMenuCloseAndReaderInnerContextKey();
  console.log("r11-w2-renderer-ui-fixes-ok (12/12 JSDOM fixes verified)");
}

// ---------- Live Headless Chrome CDP Verification ----------
function findChrome() {
  const candidates = [
    process.env.CHROME_PATH,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

function startStaticServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const cleanUrl = decodeURIComponent((req.url || "/").split("?")[0]);
      if (cleanUrl === "/favicon.ico") {
        res.writeHead(204);
        res.end();
        return;
      }
      if (cleanUrl === "/renderer/features-catalog.js" && !fs.existsSync(path.join(root, "renderer", "features-catalog.js"))) {
        res.writeHead(200, { "Content-Type": "text/javascript; charset=utf-8" });
        res.end("");
        return;
      }
      const rel = cleanUrl === "/" ? "renderer/index.html" : cleanUrl.replace(/^\/+/, "");
      const target = path.resolve(root, rel);
      if (!target.startsWith(root + path.sep) && target !== root) {
        res.writeHead(403);
        res.end("Forbidden");
        return;
      }
      fs.readFile(target, (err, body) => {
        if (err) {
          console.error("HTTP 404:", req.url, "->", target);
          res.writeHead(404);
          res.end("Not found");
          return;
        }
        res.writeHead(200, { "Content-Type": contentTypeFor(target) });
        res.end(body);
      });
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, baseUrl: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function connectCdp(chromePath) {
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-r11w2-cdp-"));
  const chrome = spawn(chromePath, [
    "--headless=new",
    "--disable-gpu",
    "--no-sandbox",
    "--remote-debugging-port=0",
    `--user-data-dir=${userDataDir}`,
    "about:blank",
  ], { stdio: ["ignore", "pipe", "pipe"] });

  const wsUrl = await new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("Chrome DevTools startup timed out")), 15000);
    let stderr = "";
    chrome.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timeout);
        resolve(match[1]);
      }
    });
    chrome.on("exit", (code) => {
      clearTimeout(timeout);
      reject(new Error(`Chrome exited early (${code}): ${stderr}`));
    });
  });

  const targetRes = await fetch(`${wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "")}/json/new?about:blank`, { method: "PUT" });
  const target = await targetRes.json();
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  const errors = [];
  ws.addEventListener("message", (event) => {
    const msg = JSON.parse(event.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
      else resolve(msg.result);
    } else if (msg.method === "Runtime.exceptionThrown") {
      errors.push(msg.params?.exceptionDetails?.text || "Runtime.exceptionThrown");
    } else if (msg.method === "Log.entryAdded" && msg.params?.entry?.level === "error") {
      errors.push(msg.params.entry.text);
    }
  });

  const cdp = (method, params = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const evalPage = async (expression) => {
    const res = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (res.exceptionDetails) {
      throw new Error(`CDP eval error: ${res.exceptionDetails.exception?.description || res.exceptionDetails.text}`);
    }
    return res.result?.value;
  };
  await cdp("Page.enable");
  await cdp("Runtime.enable");
  await cdp("Log.enable");
  return { chrome, ws, userDataDir, cdp, evalPage, errors };
}

async function runCdpTests() {
  const chromePath = findChrome();
  if (!chromePath) {
    throw new Error("Headless Chrome binary not found for --cdp run");
  }
  const { server, baseUrl } = await startStaticServer();
  const { chrome, ws, userDataDir, cdp, evalPage, errors } = await connectCdp(chromePath);
  const cleanup = () => {
    try { ws.close(); } catch {}
    try { chrome.kill("SIGKILL"); } catch {}
    try { server.close(); } catch {}
    try { fs.rmSync(userDataDir, { recursive: true, force: true }); } catch {}
  };

  try {
    // Part 1: Main Window checks in live Chromium
    const s1 = await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        window.__cdpLogs = [];
        window.__notifTarget = { accountId: "imap1", folderId: "Orders", messageId: null };
        window.__accountsDb = [
          {
            id: "gm1", email: "gm@gmail.test", platform: "imap", profile: "gmail", imapSmtpProfile: "gmail", mailTransport: "gmail_api", authKind: "oauth2", bodyEpoch: 1,
            folders: {
              primary: [
                { id: "INBOX", name: "Inbox", wellKnownName: "inbox", total: 1 },
                { id: "Drafts", name: "Drafts", wellKnownName: "drafts", total: 1 },
                { id: "Trash", name: "Trash", wellKnownName: "deleteditems", total: 1 },
              ],
              more: [{ id: "Label_Work", providerId: "Label_Work", name: "Work", editable: true }],
            },
          },
          {
            id: "imap1", email: "im@imap.test", platform: "imap", bodyEpoch: 1,
            folders: {
              primary: [
                { id: "INBOX", name: "Inbox", wellKnownName: "inbox", total: 2 },
                { id: "Drafts", name: "Drafts", wellKnownName: "drafts", total: 1 },
                { id: "Trash", name: "Trash", wellKnownName: "deleteditems", total: 1 },
              ],
              more: [{ id: "Orders", name: "Orders", total: 0 }],
            },
          },
        ];
        window.__draftMap = new Map([
          ["d-1", { id: "d-1", accountId: "imap1", folderId: "Drafts", isDraft: true, subject: "Draft Initial", htmlBody: "<p>Draft v1</p>", textBody: "Draft v1", to: ["a@example.test"], bodyEpoch: 1, bodyVersion: 1 }],
        ]);
        const listeners = new Map();
        window.morrow = {
          on(ch, fn) { listeners.set(ch, fn); },
          removeListener() {},
          emit(ch, p) { listeners.get(ch)?.(p); },
          invoke: async (ch, p) => {
            window.__cdpLogs.push({ ch, p });
            if (ch === "mail:listAccounts") return { success: true, data: JSON.parse(JSON.stringify(window.__accountsDb)) };
            if (ch === "mail:listProviderFolders") {
              if (p.accountId === "gm1") return { success: true, data: { api: true, source: "gmail", provider: "google", accountId: "gm1", folders: [{ id: "Label_Work", name: "Work", label: "Work", editable: true }] } };
              return { success: true, data: { api: false, reason: "unsupported", folders: [] } };
            }
            if (ch === "mail:listFromCache") {
              if (p.folderId === "Drafts") return { success: true, data: { emails: [...window.__draftMap.values()], total: window.__draftMap.size, initialSyncDone: true } };
              if (p.folderId === "Trash") return { success: true, data: { emails: [{ id: "tr1", accountId: p.accountId, folderId: "Trash", subject: "Old", bodyEpoch: 1, textBody: "Trash body" }], total: 1, initialSyncDone: true } };
              if (p.folderId === "Orders") return { success: true, data: { emails: [], total: 0, initialSyncDone: true } };
              const rows = [
                { id: "m1", accountId: "gm1", folderId: "INBOX", subject: "Alpha Need", htmlBody: '<p>FindMe <a href="https://example.test/go" target="_blank" rel="noopener noreferrer">OpenLink</a></p><!-- <img src="https://comment.invalid/px.png"> -->', textBody: "FindMe", bodyEpoch: 1, bodyComplete: true },
                { id: "m2", accountId: "imap1", folderId: "INBOX", subject: "Beta Line", htmlBody: '<img alt="Line" src="https://cdn.example/line/\\npic.png"><p>Second</p>', textBody: "Second", bodyEpoch: 1, bodyComplete: true },
              ];
              const q = String(p.filterQuery || "").toLowerCase();
              const out = q ? rows.filter(r => r.subject.toLowerCase().includes(q)) : rows;
              return { success: true, data: { emails: out, total: out.length, initialSyncDone: true } };
            }
            if (ch === "mail:openEmail") {
              if (p.emailId === "d-1") {
                const row = window.__draftMap.get("d-1");
                return row ? { success: true, data: { email: { ...row } } } : { success: true, data: { email: null } };
              }
              const fixed = p.emailId === "m1"
                ? { id: "m1", accountId: "gm1", folderId: "INBOX", subject: "Alpha Need", from: "gm-sender@example.test", htmlBody: '<p>FindMe <a href="https://example.test/go" target="_blank" rel="noopener noreferrer">OpenLink</a></p><!-- <img src="https://comment.invalid/px.png"> -->', textBody: "FindMe", bodyEpoch: 1, bodyComplete: true }
                : p.emailId === "m2"
                ? { id: "m2", accountId: "imap1", folderId: "INBOX", subject: "Beta Line", htmlBody: '<img alt="Line" src="https://cdn.example/line/\\npic.png"><p>Second</p>', textBody: "Second", bodyEpoch: 1, bodyComplete: true }
                : { id: "tr1", accountId: p.accountId || "imap1", folderId: "Trash", subject: "Old", textBody: "Trash body", bodyEpoch: 1, bodyComplete: true };
              return { success: true, data: { email: fixed, threadMessages: [fixed] } };
            }
            if (ch === "mail:takeNotificationTarget") return { success: true, data: window.__notifTarget };
            if (ch === "mail:markReadBatch") return { success: true, data: { outcomes: [{ id: "m1", status: "completed" }], pending: [] } };
            if (ch === "mail:listSnoozed" || ch === "mail:listScheduled" || ch === "mail:localFolders") return { success: true, data: [] };
            if (ch === "morrow:configGetMailView") return { layout: "right", listHeight: 320 };
            if (ch === "morrow:configGetConversationViewEnabled" || ch === "morrow:configGetShowFolderChips"
              || ch === "morrow:configGetSnoozeEffective" || ch === "morrow:configGetSidebarGmailFoldersExpanded"
              || ch === "morrow:configGetSidebarOutlookFoldersExpanded") return true;
            if (ch === "morrow:configGetAutoLoadRemoteImages") return false;
            if (ch === "morrow:configGetSidebarCollapsedFolders" || ch === "morrow:configGetSidebarAccountFoldersExpanded") return {};
            if (ch === "morrow:configGetAccent") return "#193C34";
            if (ch === "config:getTheme") return "light";
            if (ch === "morrow:configGetUndoSendDelaySeconds") return 30;
            if (ch === "morrow:configGetSyncHorizonDays" || ch === "morrow:configGetDefaultScheduleDelayMinutes") return 0;
            if (ch === "morrow:configGetComposeQuoteWidth") return 420;
            if (ch === "morrow:configGetTranslateTargetLanguage") return "en";
            if (ch === "morrow:configGetTimeFormat" || ch === "morrow:configGetDateFormat") return "system";
            return { success: true, data: {} };
          },
        };
      })();`,
    });
    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
    await new Promise((r) => setTimeout(r, 700));

    // Exercise Main Window UI fixes in live Chromium
    await evalPage(`(async () => {
      await boot();
      showMail();
      await selectAllInbox(false);
      await openMessage("m1", false);
    })()`);

    // Open .reader-find via button, blur to #message-list, send real Escape via CDP Input.dispatchKeyEvent
    await evalPage(`(() => {
      const btn = [...document.querySelectorAll('#reader button')].find(b => /Find in this email/.test(b.textContent));
      btn.click();
      commitSelection({ ids: ['m1', 'm2'], anchor: 'm1' });
      document.getElementById('message-list').focus();
    })()`);
    const findOpenedCdp = await evalPage(`!!document.querySelector('form.reader-find:not([hidden])')`);
    assert.equal(findOpenedCdp, true, "CDP .reader-find should open");

    await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
    const afterEscapeFind = await evalPage(`({ findOpen: !!document.querySelector('form.reader-find:not([hidden])'), selected: state.selectedIds.slice() })`);
    assert.equal(afterEscapeFind.findOpen, false);
    assert.deepEqual(afterEscapeFind.selected, ["m1", "m2"]);

    // Focus #select-visible and clear via real Escape keydown
    await evalPage(`document.getElementById('select-visible').focus()`);
    await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
    assert.deepEqual(await evalPage(`state.selectedIds.slice()`), []);

    // Focus inner link in #reader .body & send real Shift+F10 -> #organize-menu opens -> openDialog closes it
    await evalPage(`document.querySelector('#reader .body a[href]').focus()`);
    await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "F10", code: "F10", shiftKey: true, modifiers: 8, windowsVirtualKeyCode: 121 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "F10", code: "F10", shiftKey: true, modifiers: 8, windowsVirtualKeyCode: 121 });
    const innerMenuOpened = await evalPage(`!document.getElementById('organize-menu').hidden`);
    assert.equal(innerMenuOpened, true, "CDP Shift+F10 on inner link in #reader .body opens #organize-menu");
    await evalPage(`openDialog('about-dialog');`);
    assert.equal(await evalPage(`document.getElementById('organize-menu').hidden`), true);
    await evalPage(`document.getElementById('about-dialog').close();`);

    // Bug #2 & #5 checks in live Chromium
    const cdpMainRes = await evalPage(`(async () => {
      const m1ReaderText = document.getElementById('reader').textContent;
      const m1HasCommentBanner = /remote image/i.test(m1ReaderText);
      await openMessage('m2', false);
      const m2HasLoadBtn = [...document.querySelectorAll('#reader button')].some(b => /load remote/i.test(b.textContent));

      // Bug #3 Drafts live compose sync & send sync
      await selectFolder('imap1', 'Drafts');
      await openMessage('d-1', false);
      const beforeEdit = document.getElementById('reader').textContent;
      window.__draftMap.set('d-1', { id: 'd-1', accountId: 'imap1', folderId: 'Drafts', isDraft: true, subject: 'Draft Live Updated', htmlBody: '<p>Draft v2</p>', textBody: 'Draft v2', to: ['a@example.test'], bodyEpoch: 1, bodyVersion: 2 });
      onEmailsUpdated({ accountId: 'imap1', folderId: 'Drafts' });
      await new Promise(r => setTimeout(r, 220));
      const afterEdit = document.getElementById('reader').textContent;
      window.__draftMap.delete('d-1');
      onAccountsUpdated({ source: 'server', accounts: JSON.parse(JSON.stringify(window.__accountsDb)) });
      await new Promise(r => setTimeout(r, 220));
      const afterSendOpen = state.email;
      const afterSendListLen = state.emails.length;

      // Bug #7 Gmail custom sidebar label context menu -> never imap move
      document.querySelector('button.folder[data-account-id="gm1"][data-folder-id="Label_Work"]').closest('.folder-line')
        .dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 25, clientY: 25 }));
      const moveBtn = [...document.querySelectorAll('#organize-menu button')].find(b => b.textContent === 'Move…');
      moveBtn.click();
      const sidebarMoveKind = moveSession?.kind || '';
      closeMovePicker();

      // Bug #8 Notification click closes #settings and reports Orders is open
      document.getElementById('settings').showModal();
      await onMailNotificationClick();
      const settingsClosed = !document.getElementById('settings').open;
      const notifStatus = document.getElementById('status').textContent;

      // Bug #9 Trash disables #selection-trash and Delete shortcut
      await selectFolder('imap1', 'Trash');
      commitSelection({ ids: ['tr1'], anchor: 'tr1' });
      const trashDisabled = document.getElementById('selection-trash').disabled;
      const deleteInTrash = mailShortcut({ key: 'Delete' }, mailShortcutContext({}));

      return {
        m1HasCommentBanner, m2HasLoadBtn, beforeEdit, afterEdit,
        afterSendOpen, afterSendListLen, sidebarMoveKind,
        settingsClosed, notifStatus, trashDisabled, deleteInTrash,
      };
    })()`);
    assert.equal(cdpMainRes.m1HasCommentBanner, false);
    assert.equal(cdpMainRes.m2HasLoadBtn, true);
    assert.match(cdpMainRes.beforeEdit, /Draft v1/);
    assert.match(cdpMainRes.afterEdit, /Draft v2/);
    assert.equal(cdpMainRes.afterSendOpen, null);
    assert.equal(cdpMainRes.afterSendListLen, 0);
    assert.equal(cdpMainRes.sidebarMoveKind, "gmail");
    assert.equal(cdpMainRes.settingsClosed, true);
    assert.equal(cdpMainRes.notifStatus, "That message is no longer available. Orders is open.");
    assert.equal(cdpMainRes.trashDisabled, true);
    assert.equal(cdpMainRes.deleteInTrash, "");

    // Part 2: Standalone Compose window (?role=compose) via CDP
    await cdp("Page.removeScriptToEvaluateOnNewDocument", { identifier: s1.identifier });
    const s2 = await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        window.__composeCalls = [];
        window.morrow = {
          on() {},
          removeListener() {},
          pullComposeSeed: async () => ({
            kind: "all",
            accountId: "a1",
            sourceMessageId: "m1",
            quoteEmail: {
              id: "m1", accountId: "a1", bodyEpoch: 1,
              from: "Alice <alice@example.com>",
              to: 'me@example.com, "Doe, Jane" <jane@example.com>',
              cc: "bob@example.com",
            },
          }),
          invoke: async (ch, p) => {
            window.__composeCalls.push({ ch, p });
            if (ch === "mail:listAccounts") return { success: true, data: [{ id: "a1", email: "me@example.com", platform: "imap", bodyEpoch: 1 }] };
            if (ch === "mail:getComposeContext") {
              return {
                success: true,
                data: {
                  fromAddress: "me@example.com",
                  fromDisplayName: "Me",
                  selfAddresses: ["me@example.com"],
                  sendAs: [{ email: "me@example.com", displayName: "Me" }],
                  replyTo: [],
                  seed: { to: "Alice <alice@example.com>", cc: '"Doe, Jane" <jane@example.com>, bob@example.com' },
                  settings: {},
                },
              };
            }
            if (ch === "config:getTheme") return "light";
            if (ch === "morrow:configGetAccent") return "#193C34";
            if (ch === "morrow:configGetComposeQuoteWidth") return 420;
            if (ch === "morrow:configGetDefaultScheduleDelayMinutes") return 0;
            if (ch === "morrow:configGetUndoSendDelaySeconds") return 30;
            if (ch === "morrow:configGetTranslateTargetLanguage") return "en";
            if (ch === "morrow:configGetTimeFormat" || ch === "morrow:configGetDateFormat") return "system";
            return { success: true, data: {} };
          },
        };
      })();`,
    });
    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html?role=compose` });
    await new Promise((r) => setTimeout(r, 600));
    await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: ",", metaKey: true, modifiers: 4, windowsVirtualKeyCode: 188 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: ",", metaKey: true, modifiers: 4, windowsVirtualKeyCode: 188 });
    await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "n", ctrlKey: true, modifiers: 2, windowsVirtualKeyCode: 78 });
    await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "n", ctrlKey: true, modifiers: 2, windowsVirtualKeyCode: 78 });
    const composeCdp = await evalPage(`({
      to: document.getElementById('compose-to').value,
      cc: document.getElementById('compose-cc').value,
      settingsOpen: document.getElementById('settings').open,
      composeCalls: window.__composeCalls.map(x => x.ch),
    })`);
    assert.equal(composeCdp.to, "Alice <alice@example.com>");
    assert.equal(composeCdp.cc, '"Doe, Jane" <jane@example.com>, bob@example.com');
    assert.equal(composeCdp.settingsOpen, false);
    assert.ok(!composeCdp.composeCalls.includes("compose:open"));

    // Part 3: Standalone Reader window (?role=reader) via CDP
    await cdp("Page.removeScriptToEvaluateOnNewDocument", { identifier: s2.identifier });
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        window.__readerWindowCalls = [];
        window.morrow = {
          on() {},
          removeListener() {},
          pullReaderSeed: async () => ({ accountId: "g1", messageId: "m-read", keepUnread: true }),
          invoke: async (ch, p) => {
            window.__readerWindowCalls.push({ ch, p });
            if (ch === "mail:listAccounts") {
              return { success: true, data: [{ id: "g1", email: "g@gmail.test", platform: "imap", profile: "gmail", imapSmtpProfile: "gmail", mailTransport: "gmail_api", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox" }], more: [] } }] };
            }
            if (ch === "mail:openEmail") {
              return {
                success: true,
                data: {
                  email: {
                    id: "m-read", accountId: "g1", folderId: "INBOX", subject: "Gmail Window",
                    from: "boss@example.com", to: ["g@gmail.test"], labelIds: ["Label_Pri"],
                    textBody: "Standalone reader body", bodyEpoch: 1, bodyComplete: true, unread: false,
                  },
                },
              };
            }
            if (ch === "mail:listProviderFolders") {
              return { success: true, data: { api: true, source: "gmail", provider: "google", accountId: "g1", folders: [{ id: "Label_Pri", name: "Priority", label: "Priority", editable: true }] } };
            }
            if (ch === "config:getTheme") return "light";
            if (ch === "morrow:configGetAccent") return "#193C34";
            if (ch === "morrow:configGetAutoLoadRemoteImages") return false;
            if (ch === "morrow:configGetTimeFormat" || ch === "morrow:configGetDateFormat") return "system";
            if (ch === "morrow:configGetConversationViewEnabled" || ch === "morrow:configGetSnoozeEffective") return true;
            if (ch === "morrow:configGetTranslateTargetLanguage") return "en";
            return { success: true, data: {} };
          },
        };
      })();`,
    });
    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html?role=reader` });
    await new Promise((r) => setTimeout(r, 600));
    const readerCdp = await evalPage(`(() => {
      openOrganizeMenu(state.email, 20, 20, undefined, { reader: true });
      const labelsBtn = [...document.querySelectorAll('#organize-menu button')].find(b => b.textContent === 'Labels…');
      return {
        calledProviderFolders: window.__readerWindowCalls.some(x => x.ch === 'mail:listProviderFolders'),
        labelsActionPresent: !!document.querySelector('#reader [data-action="labels"]'),
        labelsEnabled: !!(labelsBtn && !labelsBtn.disabled),
      };
    })()`);
    assert.equal(readerCdp.calledProviderFolders, true);
    assert.equal(readerCdp.labelsActionPresent, true);
    assert.equal(readerCdp.labelsEnabled, true);

    assert.deepEqual(errors, [], `Unexpected Chromium console/runtime errors: ${errors.join("; ")}`);
    console.log("cdp-r11-w2-ok");
  } finally {
    cleanup();
  }
}

async function main() {
  if (process.argv.includes("--cdp")) {
    await runOfflineTests();
    await runCdpTests();
  } else {
    await runOfflineTests();
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
