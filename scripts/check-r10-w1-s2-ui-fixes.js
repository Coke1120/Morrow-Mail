// Regression checks for R10 Wave 1 S2 renderer fixes:
// 1. Provider Tools folderActionOwner parentId consistency (Gmail & Outlook top-level/nested)
// 2. removeAccount resets inboxRulesAccountId, inboxRulesState, calendarCache, providerFolders
// 3. All Accounts snooze merge across background refreshes + single expiry auto-wakeup & cleanup
//
// Run offline JSDOM checks: node scripts/check-r10-w1-s2-ui-fixes.js
// Run live Headless Chrome CDP checks: node scripts/check-r10-w1-s2-ui-fixes.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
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

function bootJsdomHarness() {
  const html = fs.readFileSync(path.join(root, "renderer", "index.html"), "utf8");
  const dom = new JSDOM(html, { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true });
  const { window } = dom;
  window.HTMLElement.prototype.scrollIntoView = () => {};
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
  const vm = require("node:vm");
  const ctx = dom.getInternalVMContext();
  window.morrowComposePolicy = require(path.join(root, "shared", "compose-policy"));
  window.morrowMailContextOwner = require(path.join(root, "shared", "mail-context-owner"));
  for (const script of ["mail-html-sanitizer", "compose-format"]) {
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", `${script}.js`), "utf8"), ctx);
  }
  vm.runInContext(loadAppJsWithoutAutoBoot(), ctx);
  return {
    dom,
    window,
    document: window.document,
    run: (code) => vm.runInContext(code, ctx),
  };
}

async function runOfflineTests() {
  const h = bootJsdomHarness();
  try {
    // 1. Provider Tools folderActionOwner parentId parity (Gmail top-level/nested + Outlook msgfolderroot)
    h.run(`
      globalThis.__ipcCalls = [];
      call = async (channel, payload) => {
        __ipcCalls.push({ channel, payload });
        if (channel === "mail:listProviderFolders") {
          return state.providerFolders;
        }
        return { ok: true };
      };
      confirmsBefore = () => true;
      askConfirm = async (opts) => ({ ok: true, name: opts.name + "Renamed" });
      showStatus = () => {};
      state.accounts = [
        { id: "gm1", email: "gm@example.invalid", platform: "imap", profile: "gmail", imapSmtpProfile: "gmail", mailTransport: "gmail_api", authKind: "oauth2", folders: [{ id: "INBOX", name: "Inbox" }] },
        { id: "ms1", email: "ms@example.invalid", platform: "imap", profile: "outlook", imapSmtpProfile: "outlook", mailTransport: "graph", authKind: "oauth2", folders: [{ id: "INBOX", name: "Inbox" }] },
      ];
      state.accountId = "gm1";
      state.providerFolders = {
        accountId: "gm1",
        api: true,
        provider: "google",
        folders: [
          { id: "INBOX", name: "INBOX", type: "system", editable: false },
          { id: "Label_1", name: "Work", type: "user", editable: true },
          { id: "Label_2", name: "Work/Travel", type: "user", editable: true },
        ],
      };
    `);
    await h.run(`confirmRenameFolder(providerLabelTree(state.providerFolders.folders)[1], "gmail")`);
    await h.run(`confirmRenameFolder(providerLabelTree(state.providerFolders.folders)[2], "gmail")`);
    const gmailRenames = h.run(`__ipcCalls.filter(c => c.channel === "mail:renameProviderFolder").map(c => c.payload)`);
    assert.equal(gmailRenames.length, 2, "both top-level and nested Gmail renames must pass folderActionOwner");
    assert.deepEqual(
      JSON.parse(JSON.stringify(gmailRenames.map((r) => [r.folderId, r.name]))),
      [["Label_1", "WorkRenamed"], ["Label_2", "Work/TravelRenamed"]],
    );

    // Outlook folder with parentId: "msgfolderroot" -> tree converts parentId to "" -> must still pass owner check
    h.run(`
      __ipcCalls = [];
      state.accountId = "ms1";
      state.providerFolders = {
        accountId: "ms1",
        api: true,
        provider: "microsoft",
        folders: [
          { id: "f1", name: "Projects", parentId: "msgfolderroot", type: "user", editable: true },
          { id: "f2", name: "Q1", parentId: "f1", type: "user", editable: true },
        ],
      };
    `);
    await h.run(`confirmRenameFolder(providerLabelTree(state.providerFolders.folders)[0], "outlook")`);
    await h.run(`confirmRenameFolder(providerLabelTree(state.providerFolders.folders)[1], "outlook")`);
    const msRenames = h.run(`__ipcCalls.filter(c => c.channel === "mail:renameProviderFolder").map(c => c.payload)`);
    assert.equal(msRenames.length, 2, "both msgfolderroot and nested Outlook renames must pass folderActionOwner");

    // Mutated folder while confirmation dialog is open MUST still be blocked
    h.run(`
      askConfirm = async (opts) => {
        state.providerFolders.folders[0].name = "ChangedExternally";
        return { ok: true, name: "BlockedAttempt" };
      };
    `);
    await assert.rejects(
      h.run(`confirmRenameFolder(providerLabelTree(state.providerFolders.folders)[0], "outlook")`),
      /changed while this action was being reviewed/,
    );

    // 2. removeAccount resets inboxRulesAccountId, inboxRulesState, calendarCache, providerFolders
    h.run(`
      globalThis.__accountsList = [
        { id: "acc1", email: "one@example.invalid", platform: "imap", folders: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }] },
        { id: "acc2", email: "two@example.invalid", platform: "imap", folders: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }] },
      ];
      state.accounts = __accountsList.slice();
      state.accountId = "acc1";
      state.folderId = "INBOX";
      state.settingsAccountId = "acc1";
      state.providerFolders = { accountId: "acc1", api: true, folders: [{ id: "L1", name: "One" }] };
      calendarCache.set(JSON.stringify(["acc1", "2026-12-01", []]), { payload: { api: true }, at: Date.now() });
      calendarCache.set(JSON.stringify(["acc2", "2026-12-01", []]), { payload: { api: true }, at: Date.now() });
      state.calendarAccountId = "acc1";
      inboxRulesAccountId = "acc1";
      inboxRulesState = { api: true, accountId: "acc1", backend: "imap", rules: [{ id: "r1" }], destinations: [] };
      window.confirm = () => true;
      call = async (channel, payload) => {
        __ipcCalls.push({ channel, payload });
        if (channel === "mail:removeAccount") {
          __accountsList = __accountsList.filter(a => a.id !== payload.accountId);
          return { removed: true };
        }
        if (channel === "mail:listAccounts") return __accountsList.slice();
        if (channel === "mail:localFolders") return null;
        if (channel === "mail:listInboxRules") return { accountId: payload.accountId, api: true, backend: "imap", rules: [], destinations: [] };
        if (channel === "mail:listSnoozed") return { records: [] };
        if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") return { emails: [], total: 0, initialSyncDone: true };
        return {};
      };
    `);
    await h.run(`removeAccount()`);
    assert.equal(h.run("inboxRulesAccountId"), "acc2", "removeAccount must switch inboxRulesAccountId to remaining account");
    assert.equal(h.run("inboxRulesState.accountId"), "acc2");
    assert.equal(h.run("inboxRulesState.rules.length"), 0);
    assert.equal(h.run("state.providerFolders"), null, "providerFolders for removed account must be cleared");
    assert.equal(h.run("state.calendarAccountId"), "", "calendarAccountId for removed account must be cleared");
    assert.equal(
      h.run(`Array.from(calendarCache.keys()).some(k => k.includes('"acc1"'))`),
      false,
      "calendarCache entries for removed account must be purged",
    );
    assert.equal(
      h.run(`Array.from(calendarCache.keys()).some(k => k.includes('"acc2"'))`),
      true,
      "calendarCache entries for remaining account stay intact",
    );

    // Removing the last remaining account clears everything cleanly
    h.run(`state.settingsAccountId = "acc2";`);
    await h.run(`removeAccount()`);
    assert.equal(h.run("inboxRulesAccountId"), "");
    assert.equal(h.run("calendarCache.size"), 0);
    assert.equal(h.run("state.providerFolders"), null);

    // 3. All Accounts snooze merge across background refresh + single expiry wakeup timer
    h.run(`
      const now = Date.now();
      globalThis.__snoozeByAccount = {
        acc1: [{ threadId: "t-short", accountId: "acc1", state: "snoozed", snoozedUntil: new Date(now + 90).toISOString() }],
        acc2: [{ threadId: "t-long", accountId: "acc2", state: "snoozed", snoozedUntil: new Date(now + 20000).toISOString() }],
      };
      globalThis.__listRefreshCount = 0;
      state.accounts = [
        { id: "acc1", email: "one@example.invalid", platform: "imap", folders: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }] },
        { id: "acc2", email: "two@example.invalid", platform: "imap", folders: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }] },
      ];
      state.accountId = null;
      state.allInbox = true;
      state.view = "mail";
      state.prefs.snooze = true;
      state.emails = [
        { id: "m1", threadId: "t-short", accountId: "acc1", folderId: "INBOX", subject: "Short" },
        { id: "m2", threadId: "t-long", accountId: "acc2", folderId: "INBOX", subject: "Long" },
      ];
      state.email = state.emails[0];
      call = async (channel, payload) => {
        if (channel === "mail:listSnoozed") {
          const rows = __snoozeByAccount[payload.accountId] || [];
          const nowMs = Date.now();
          return { records: rows.filter(r => Date.parse(r.snoozedUntil) > nowMs) };
        }
        if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") {
          __listRefreshCount += 1;
          return { emails: state.emails, total: state.emails.length, initialSyncDone: true };
        }
        if (channel === "mail:listAccounts") return state.accounts;
        if (channel === "mail:localFolders") return null;
        return {};
      };
    `);
    await h.run(`loadSnoozed()`);
    assert.notEqual(h.run(`snoozedUntilOf({ id: "m1", threadId: "t-short", accountId: "acc1" })`), "");
    assert.notEqual(h.run(`snoozedUntilOf({ id: "m2", threadId: "t-long", accountId: "acc2" })`), "");
    // Background refresh with snoozeDirty = true must NOT wipe All Accounts snoozes
    h.run(`onEmailsUpdated({});`);
    await new Promise((r) => setTimeout(r, 220));
    assert.equal(h.run(`snoozedUntilOf({ id: "m1", threadId: "t-short", accountId: "acc1" })`), "", "expired snooze must auto-clear");
    assert.notEqual(h.run(`snoozedUntilOf({ id: "m2", threadId: "t-long", accountId: "acc2" })`), "", "unexpired snooze on second account must remain");
    assert.ok(h.run(`__listRefreshCount >= 1`), "expiry wakeup must refresh message list");
    h.run(`clearSnoozeExpiryTimer();`);
    assert.equal(h.run(`snoozeWakeTimer`), null, "snooze timer must be cleared cleanly");
  } finally {
    h.run(`clearSnoozeExpiryTimer();`);
    h.dom.window.close();
  }
}

async function runCdpBrowserVerification() {
  const chromePath = process.env.MORROW_CHROMIUM || process.env.CHROMIUM || "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
  if (!fs.existsSync(chromePath)) {
    throw new Error(`Chrome binary not found at ${chromePath}`);
  }
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://127.0.0.1").pathname;
    if (pathname === "/favicon.ico") {
      res.writeHead(204).end();
      return;
    }
    const target = path.resolve(root, "." + decodeURI(pathname));
    const allowedRenderer = target.startsWith(path.join(root, "renderer") + path.sep);
    const allowedShared = target.startsWith(path.join(root, "shared") + path.sep);
    if (!allowedRenderer && !allowedShared) {
      res.writeHead(403).end();
      return;
    }
    try {
      let data = fs.readFileSync(target);
      if (target === path.join(root, "renderer", "app.js")) {
        data = Buffer.from(loadAppJsWithoutAutoBoot(), "utf8");
      }
      res.setHeader("Content-Type", contentTypeFor(target));
      res.end(data);
    } catch {
      res.writeHead(404).end();
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}`;
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-r10-cdp-"));
  const chrome = spawn(
    chromePath,
    [
      "--headless=new",
      "--no-sandbox",
      "--disable-gpu",
      "--remote-debugging-port=0",
      `--user-data-dir=${userDataDir}`,
      "about:blank",
    ],
    { stdio: ["ignore", "pipe", "pipe"] },
  );

  let ws = null;
  try {
    const wsUrl = await new Promise((resolve, reject) => {
      const timeout = setTimeout(() => reject(new Error("Timed out waiting for Chrome DevTools WS URL")), 10000);
      let stderr = "";
      chrome.stderr.on("data", (chunk) => {
        stderr += chunk.toString("utf8");
        const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
        if (match) {
          clearTimeout(timeout);
          resolve(match[1]);
        }
      });
      chrome.once("exit", (code) => {
        clearTimeout(timeout);
        reject(new Error(`Chrome exited early (${code}): ${stderr}`));
      });
    });

    const targetsRes = await fetch(wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "/json/list"));
    const targets = await targetsRes.json();
    const pageTarget = targets.find((t) => t.type === "page");
    assert.ok(pageTarget && pageTarget.webSocketDebuggerUrl, "Expected headless Chrome page target");

    ws = new WebSocket(pageTarget.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener("open", resolve, { once: true });
      ws.addEventListener("error", reject, { once: true });
    });

    let msgId = 0;
    const pending = new Map();
    ws.addEventListener("message", (event) => {
      const msg = JSON.parse(event.data);
      if (msg.id && pending.has(msg.id)) {
        const { resolve, reject } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message));
        else resolve(msg.result);
      }
    });
    const cdp = (method, params = {}) =>
      new Promise((resolve, reject) => {
        const id = ++msgId;
        pending.set(id, { resolve, reject });
        ws.send(JSON.stringify({ id, method, params }));
      });
    const evalPage = async (expression) => {
      const res = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
      if (res.exceptionDetails) {
        const detail = res.exceptionDetails.exception?.description || res.exceptionDetails.text || "Evaluation failed";
        throw new Error(detail);
      }
      return res.result?.value;
    };

    await cdp("Runtime.enable");
    await cdp("Page.enable");
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        window.__cdpLogs = [];
        const now = Date.now();
        window.__liveAccounts = [
          { id: "gm-1", email: "gm@fixture.invalid", name: "Gmail", platform: "imap", profile: "gmail", imapSmtpProfile: "gmail", mailTransport: "gmail_api", authKind: "oauth2", delimiter: "/", folders: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }] },
          { id: "ms-1", email: "ms@fixture.invalid", name: "Outlook", platform: "imap", profile: "outlook", imapSmtpProfile: "outlook", mailTransport: "graph", authKind: "oauth2", delimiter: "/", folders: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }] },
        ];
        window.__providerMap = {
          "gm-1": {
            accountId: "gm-1",
            api: true,
            provider: "google",
            folders: [
              { id: "INBOX", name: "INBOX", type: "system", editable: false },
              { id: "Label_Work", name: "Work", type: "user", editable: true },
              { id: "Label_Sub", name: "Work/Sub", type: "user", editable: true },
            ],
          },
          "ms-1": {
            accountId: "ms-1",
            api: true,
            provider: "microsoft",
            folders: [
              { id: "f-root", name: "Projects", parentId: "msgfolderroot", type: "user", editable: true },
            ],
          },
        };
        window.__snoozeDb = {
          "gm-1": [{ threadId: "th-expire", accountId: "gm-1", state: "snoozed", snoozedUntil: new Date(now + 280).toISOString() }],
          "ms-1": [{ threadId: "th-stay", accountId: "ms-1", state: "snoozed", snoozedUntil: new Date(now + 60000).toISOString() }],
        };
        window.__allEmails = [
          { id: "e1", threadId: "th-expire", accountId: "gm-1", folderId: "INBOX", subject: "Expiring Snooze", from: "a@fixture.invalid", date: new Date(now).toISOString(), bodyComplete: true, textBody: "Hello" },
          { id: "e2", threadId: "th-stay", accountId: "ms-1", folderId: "INBOX", subject: "Long Snooze", from: "b@fixture.invalid", date: new Date(now).toISOString(), bodyComplete: true, textBody: "World" },
        ];
        window.morrow = {
          on() {},
          invoke: async (ch, p = {}) => {
            window.__cdpLogs.push({ ch, p });
            if (ch === "mail:listAccounts") return { success: true, data: window.__liveAccounts };
            if (ch === "mail:localFolders") return { success: true, data: null };
            if (ch === "mail:listProviderFolders") return { success: true, data: window.__providerMap[p.accountId] || { api: false, folders: [] } };
            if (ch === "mail:renameProviderFolder") return { success: true, data: { id: p.folderId, name: p.name, type: "user", editable: true } };
            if (ch === "mail:listSnoozed") {
              const rows = (window.__snoozeDb[p.accountId] || []).filter(r => Date.parse(r.snoozedUntil) > Date.now());
              return { success: true, data: { records: rows } };
            }
            if (ch === "mail:listFromCache" || ch === "mail:listFromNetwork") return { success: true, data: { emails: window.__allEmails, total: window.__allEmails.length, initialSyncDone: true } };
            if (ch === "mail:openEmail" || ch === "mail:getEmail") {
              const found = window.__allEmails.find(e => e.id === p.emailId) || window.__allEmails[0];
              return { success: true, data: { email: found, threadMessages: [found] } };
            }
            if (ch === "mail:listInboxRules") return { success: true, data: { accountId: p.accountId, api: true, backend: "imap", rules: [], destinations: [] } };
            if (ch === "mail:removeAccount") { window.__liveAccounts = window.__liveAccounts.filter(a => a.id !== p.accountId); return { success: true, data: {} }; }
            if (ch === "mail:listSignatures" || ch === "mail:listTemplates") return { success: true, data: [] };
            if (ch === "morrow:configGetSnoozeEffective" || ch === "morrow:configGetConversationViewEnabled" || ch === "morrow:configGetShowFolderChips") return true;
            if (ch === "config:getTheme") return "light";
            if (ch === "morrow:configGetAccent") return "#193C34";
            if (ch === "morrow:configGetMailView") return { layout: "right", listHeight: 320 };
            if (ch === "morrow:configGetSidebarCollapsedFolders" || ch === "morrow:configGetSidebarAccountFoldersExpanded") return {};
            if (ch === "morrow:configGetUndoSendDelaySeconds") return 30;
            if (ch === "morrow:configGetComposeQuoteWidth") return 420;
            if (ch === "morrow:configGetSyncHorizonDays" || ch === "morrow:configGetDefaultScheduleDelayMinutes") return 0;
            if (ch === "morrow:configGetTimeFormat" || ch === "morrow:configGetDateFormat") return "system";
            if (ch === "morrow:configGetTranslateTargetLanguage") return "zh-Hant";
            return { success: true, data: {} };
          },
        };
      })();`,
    });
    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
    await new Promise((resolve) => setTimeout(resolve, 600));

    const result = await evalPage(`(async () => {
      window.confirm = () => true;
      await boot();

      // A. Provider Tools UI: right-click nested Gmail label -> click Rename -> confirm
      state.accountId = "gm-1";
      await loadProviderFolders(accountGen);
      showProviderPage();
      const details = document.querySelector("#provider-content details.provider-tools");
      if (details) details.open = true;
      const rows = [...document.querySelectorAll("#provider-folders .provider-row")];
      const workRow = rows.find(r => r.dataset.dropId === "Label_Work");
      workRow.click();
      const subRow = [...document.querySelectorAll("#provider-folders .provider-row")].find(r => r.dataset.dropId === "Label_Sub");
      subRow.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 20, clientY: 20 }));
      const menuLabels = [...document.querySelectorAll("#organize-menu button")].map(b => b.textContent);
      const renameBtn = [...document.querySelectorAll("#organize-menu button")].find(b => b.textContent === "Rename");
      renameBtn.click();
      document.getElementById("confirm-name").value = "Work/SubRenamed";
      document.getElementById("confirm-form").dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      await new Promise(r => setTimeout(r, 80));

      // B. All Accounts Snooze merge + background refresh retention + auto expiry wakeup
      window.__snoozeDb["gm-1"][0].snoozedUntil = new Date(Date.now() + 280).toISOString();
      showMail();
      await selectAllInbox(false);
      await new Promise(r => setTimeout(r, 40));
      await openMessage("e1", false);
      const beforeRefreshSnooze = document.querySelector('#reader [data-action="snooze"]')?.options?.[0]?.textContent || "";
      onEmailsUpdated({});
      await new Promise(r => setTimeout(r, 170));
      const afterRefreshWhileActive = snoozedUntilOf({ id: "e2", threadId: "th-stay", accountId: "ms-1" });
      await new Promise(r => setTimeout(r, 220));
      const afterExpiryText = document.querySelector('#reader [data-action="snooze"]')?.options?.[0]?.textContent || "";

      // C. Remove Account resets inboxRulesAccountId
      inboxRulesAccountId = "gm-1";
      state.settingsAccountId = "gm-1";
      await removeAccount();
      const rulesAccAfterRemove = inboxRulesAccountId;
      clearSnoozeExpiryTimer();

      return {
        menuLabels,
        renamePayloads: window.__cdpLogs.filter(x => x.ch === "mail:renameProviderFolder").map(x => x.p),
        beforeRefreshSnooze,
        afterRefreshWhileActive: Boolean(afterRefreshWhileActive),
        afterExpiryText,
        rulesAccAfterRemove,
      };
    })()`);

    assert.equal(result.menuLabels.includes("Rename"), true, "Gmail user label menu must include Rename");
    assert.equal(result.renamePayloads.length, 1, "Nested Gmail label rename must reach mail:renameProviderFolder");
    assert.deepEqual(result.renamePayloads[0], { accountId: "gm-1", folderId: "Label_Sub", name: "Work/SubRenamed" });
    assert.equal(result.beforeRefreshSnooze, "Snoozed", "Reader must show Snoozed in All Accounts view");
    assert.equal(result.afterRefreshWhileActive, true, "Unexpired snooze on second account must survive background refresh");
    assert.equal(result.afterExpiryText, "Snooze", "Expired snooze must auto-clear on timer wakeup");
    assert.equal(result.rulesAccAfterRemove, "ms-1", "Removing gm-1 must update inboxRulesAccountId to ms-1");
    console.log("cdp-r10-w1-s2-ok");
  } finally {
    if (ws) ws.close();
    chrome.kill("SIGKILL");
    server.close();
    fs.rmSync(userDataDir, { recursive: true, force: true });
  }
}

async function run() {
  await runOfflineTests();
  console.log("r10-w1-s2-ui-fixes-ok");
  if (process.argv.includes("--cdp")) {
    await runCdpBrowserVerification();
  }
}

module.exports = { run };
if (require.main === module) {
  run().catch((error) => {
    console.error(error);
    process.exitCode = 1;
  });
}
