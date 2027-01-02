// Regression checks for R14-W1a stuck-spinner fixes (4 cases + live --cdp):
// 1. mail-templates.js: leaving Templates while mail:listTemplates is pending clears #templates-list .body-pending and resets pageMailbox so returning reloads cleanly.
// 2. app.js loadInboxRules(): mismatched accountId / null payload throws inside try/catch, resets inboxRulesState.loading=false, and clears #inbox-rules-list .body-pending.
// 3. app.js readScheduled(): concurrent includeRows:false advancing scheduledGen no longer skips setScheduledLoading(false), clearing .scheduled-pending-item and #scheduled[aria-busy].
// 4. app.js invalidateReaderOpen() callers: selectAggregateMail (staying && !state.email), rememberSelection (off-mail view), and restoreReaderHistoryEntry (sameView) clear #reader[aria-busy]/.body-pending.
//
// Run offline JSDOM checks: node scripts/check-r14-w1a-spinner-stuck-fixes.js
// Run live Headless Chrome CDP checks: node scripts/check-r14-w1a-spinner-stuck-fixes.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { resolveChromiumExecutable, launchCdpBrowser, waitForDevToolsUrl } = require("./lib/test-chromium");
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
  return "application/octet-stream";
}

function loadRendererScriptWithoutAutoBoot(relPath) {
  const src = fs.readFileSync(path.join(root, relPath), "utf8");
  return relPath.endsWith("app.js") ? src.replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "") : src;
}

function bootJsdomHarness({ url = "https://fixture.invalid/", stubVacation = true } = {}) {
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
  if (!window.matchMedia) {
    window.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
  }
  if (!window.HTMLDialogElement.prototype.showModal) {
    window.HTMLDialogElement.prototype.showModal = function () {
      this.open = true;
      this.setAttribute("open", "");
    };
    window.HTMLDialogElement.prototype.close = function () {
      this.open = false;
      this.removeAttribute("open");
      this.dispatchEvent(new window.Event("close"));
    };
  }
  if (!window.CSS || !window.CSS.highlights) {
    const hl = new Map();
    window.CSS = {
      highlights: {
        set: (k, v) => hl.set(k, v),
        get: (k) => hl.get(k),
        delete: (k) => hl.delete(k),
        has: (k) => hl.has(k),
        clear: () => hl.clear(),
      },
    };
  }
  const ctx = dom.getInternalVMContext();
  window.morrowComposePolicy = require(path.join(root, "shared", "compose-policy"));
  window.morrowMailContextOwner = require(path.join(root, "shared", "mail-context-owner"));
  window.morrowMailColumns = require(path.join(root, "shared", "mail-columns"));
  for (const script of [
    "renderer/motion.bundle.js",
    "renderer/mail-html-sanitizer.js",
    "renderer/compose-format.js",
    "renderer/reader-find.js",
    "renderer/reader-links.js",
    "renderer/reader-navigation.js",
    "renderer/mail-templates.js",
    "renderer/app.js",
  ]) {
    vm.runInContext(loadRendererScriptWithoutAutoBoot(script), ctx);
  }
  if (stubVacation) {
    vm.runInContext("if (typeof refreshMailVacation === 'function') refreshMailVacation = async () => {};", ctx);
  }
  return {
    dom,
    window,
    document: window.document,
    run: (code) => vm.runInContext(code, ctx),
  };
}

function tick(ms = 0) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function testBug1MailTemplatesLeaveClear() {
  const h = bootJsdomHarness();
  try {
    await h.run(`(async () => {
      state.accounts = [{ id: "acc1", email: "user@example.test", isLocal: false, platform: "imap", folders: { primary: [], more: [] } }];
      state.accountId = "acc1";
      state.allInbox = false;
      state.outbox = false;
      globalThis.__tplCalls = [];
      call = async (ch) => {
        if (ch === "mail:listTemplates") {
          return new Promise((resolve, reject) => { globalThis.__tplCalls.push({ resolve, reject }); });
        }
        return {};
      };
      wire();

      // 1a. Switch away via showPrimary while mail:listTemplates is pending -> immediate cleanup + later late settle no-ops + return reload works
      showPrimary("templates", "templates-panel");
      const p1 = window.morrowMailTemplates.refresh(true);
      if (!document.querySelector("#templates-list > li.body-pending")) throw new Error("expected initial templates spinner");
      showPrimary("mail", "shell");
      if (document.querySelector("#templates-list > li.body-pending")) throw new Error("leaving templates via showPrimary must clear spinner");
      if (document.getElementById("templates-status").textContent !== "") throw new Error("leaving templates must clear loading status");
      globalThis.__tplCalls[0].resolve([{ id: "t1", name: "Old", subject: "S", htmlBody: "<p>Old</p>" }]);
      await p1;
      if (document.querySelector("#templates-list > li.body-pending")) throw new Error("late resolve must not leave spinner");

      // Return without force=true (e.g., renderAccounts -> refresh()) must reload instead of early-returning on stale pageMailbox
      showPrimary("templates", "templates-panel");
      const p2 = window.morrowMailTemplates.refresh();
      if (!document.querySelector("#templates-list > li.body-pending")) throw new Error("returning to templates after aborted load must reload");
      globalThis.__tplCalls[1].resolve([{ id: "t2", name: "Welcome", subject: "Hi", htmlBody: "<p>Hi</p>" }]);
      await p2;
      if (document.querySelector("#templates-list > li.body-pending")) throw new Error("loaded templates must clear spinner");
      if (document.querySelectorAll("#templates-list button").length !== 1) throw new Error("loaded template button missing");

      // 1b. Direct state.view change (without showPrimary) followed by reject and resolve must still clear spinner & reset pageMailbox
      const p3 = window.morrowMailTemplates.refresh(true);
      if (!document.querySelector("#templates-list > li.body-pending")) throw new Error("expected spinner on forced reload");
      state.view = "mail";
      globalThis.__tplCalls[2].reject(new Error("aborted"));
      await p3;
      if (document.querySelector("#templates-list > li.body-pending")) throw new Error("rejected off-view templates call must clear spinner");
      if (document.getElementById("templates-status").textContent !== "") throw new Error("rejected off-view templates call must clear loading status");

      state.view = "templates";
      const p4 = window.morrowMailTemplates.refresh();
      if (!document.querySelector("#templates-list > li.body-pending")) throw new Error("refresh after off-view reject must reload");
      state.view = "mail";
      globalThis.__tplCalls[3].resolve([{ id: "t3", name: "Late", subject: "L", htmlBody: "<p>L</p>" }]);
      await p4;
      if (document.querySelector("#templates-list > li.body-pending")) throw new Error("resolved off-view templates call must clear spinner");
    })()`);
  } finally {
    h.dom.window.close();
  }
}

async function testBug2LoadInboxRulesMismatch() {
  const h = bootJsdomHarness();
  try {
    await h.run(`(async () => {
      state.accounts = [{ id: "acc1", email: "user@example.test", platform: "imap", folders: { primary: [], more: [] } }];
      state.accountId = "acc1";
      inboxRulesAccountId = "acc1";
      call = async (ch) => {
        if (ch === "mail:listInboxRules") return { accountId: "other-acc", backend: "imap", api: true, rules: [], destinations: [] };
        return {};
      };
      let err = null;
      try {
        await loadInboxRules();
      } catch (e) {
        err = e;
      }
      if (!err || !/did not match/.test(err.message)) throw new Error("expected mailbox mismatch throw");
      if (inboxRulesState.loading !== false) throw new Error("inboxRulesState.loading must be false after mismatch");
      if (document.querySelector("#inbox-rules-list > .body-pending")) throw new Error("#inbox-rules-list spinner must clear after mismatch");
      if (!/did not match/.test(document.getElementById("inbox-rules-note").textContent)) throw new Error("mismatch note missing");

      call = async (ch) => (ch === "mail:listInboxRules" ? null : {});
      err = null;
      try {
        await loadInboxRules();
      } catch (e) {
        err = e;
      }
      if (!err) throw new Error("expected null payload throw");
      if (inboxRulesState.loading !== false) throw new Error("inboxRulesState.loading must be false after null response");
      if (document.querySelector("#inbox-rules-list > .body-pending")) throw new Error("#inbox-rules-list spinner must clear after null response");
    })()`);
  } finally {
    h.dom.window.close();
  }
}

async function testBug3ReadScheduledConcurrent() {
  const h = bootJsdomHarness();
  try {
    await h.run(`(async () => {
      state.accounts = [{ id: "acc1", email: "user@example.test", platform: "imap", folders: { primary: [], more: [] } }];
      state.accountId = "acc1";
      state.view = "mail";
      state.outbox = false;
      scheduledRecords = [];
      wire();
      openDialog("scheduled-dialog");

      const calls = [];
      call = async (ch, p = {}) => {
        if (ch === "mail:listScheduled") {
          return new Promise((resolve) => { calls.push({ p, resolve }); });
        }
        return {};
      };

      // Start rows load (shows spinner), then concurrent includeRows:false advances scheduledGen
      const pRows = readScheduled({ outbox: false, includeRows: true, offset: 0, selectedId: "" });
      const list = document.getElementById("scheduled");
      if (!list.querySelector(":scope > .scheduled-pending-item") || list.getAttribute("aria-busy") !== "true") {
        throw new Error("expected #scheduled spinner while rows request is pending");
      }
      const pSummary = readScheduled({ outbox: false, includeRows: false, offset: 0, selectedId: "" });
      calls[1].resolve({ rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false });
      await pSummary;
      // pRows still pending -> spinner cleared once pRows settles even though gen !== scheduledGen
      calls[0].resolve({ rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false });
      await pRows;
      if (list.querySelector(":scope > .scheduled-pending-item")) throw new Error("#scheduled-pending-item remained stuck");
      if (list.getAttribute("aria-busy") === "true") throw new Error("#scheduled aria-busy remained stuck");

      // Overlapping showDialogSpinner=true requests keep spinner until newer request completes
      calls.length = 0;
      const pOld = readScheduled({ outbox: false, includeRows: true, offset: 0, selectedId: "" });
      const pNew = readScheduled({ outbox: false, includeRows: true, offset: 0, selectedId: "" });
      calls[0].resolve({ rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false });
      await pOld;
      if (!list.querySelector(":scope > .scheduled-pending-item")) throw new Error("older request must not clear newer spinner");
      calls[1].resolve({ rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false });
      await pNew;
      if (list.querySelector(":scope > .scheduled-pending-item") || list.getAttribute("aria-busy") === "true") {
        throw new Error("newer request must clear #scheduled spinner");
      }

      // Closing scheduled-dialog while loading clears spinner immediately
      calls.length = 0;
      const pClosed = readScheduled({ outbox: false, includeRows: true, offset: 0, selectedId: "" });
      if (!list.querySelector(":scope > .scheduled-pending-item")) throw new Error("expected spinner before close");
      document.getElementById("scheduled-dialog").close();
      if (list.querySelector(":scope > .scheduled-pending-item") || list.getAttribute("aria-busy") === "true") {
        throw new Error("closing scheduled-dialog must clear #scheduled spinner");
      }
      calls[0].resolve({ rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false });
      await pClosed;
    })()`);
  } finally {
    h.dom.window.close();
  }
}

async function testClue4InvalidateReaderOpenCallers() {
  const h = bootJsdomHarness();
  try {
    await h.run(`(async () => {
      state.accounts = [
        { id: "acc1", email: "a@example.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } },
        { id: "acc2", email: "b@example.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } },
      ];
      state.accountId = "acc1";
      state.folderId = "INBOX";
      state.view = "mail";
      globalThis.__openResolvers = [];
      call = async (ch) => {
        if (ch === "mail:openEmail") return new Promise((resolve) => { globalThis.__openResolvers.push(resolve); });
        if (ch === "mail:listFromCache") return { emails: [], total: 0, initialSyncDone: true };
        if (ch === "mail:listSnoozed") return [];
        return {};
      };

      const startPendingOpen = (id) => {
        state.email = null;
        state.emails = [{ id, accountId: "acc1", folderId: "INBOX", subject: "Slow msg", bodyComplete: false, hasBody: false }];
        const p = openMessage(id, true);
        const reader = document.getElementById("reader");
        if (reader.getAttribute("aria-busy") !== "true" || !reader.querySelector(":scope > .body-pending")) {
          throw new Error("expected #reader[aria-busy=true] > .body-pending");
        }
        return p;
      };

      // 4a. selectAggregateMail staying && !state.email while pending
      state.allInbox = true;
      state.allInboxUnreadOnly = false;
      state.allInboxFolder = "inbox";
      const pAgg = startPendingOpen("m-agg");
      await selectAggregateMail("unread");
      const reader = document.getElementById("reader");
      if (reader.getAttribute("aria-busy") === "true" || reader.querySelector(":scope > .body-pending")) {
        throw new Error("selectAggregateMail(staying) left #reader pending spinner stuck");
      }
      globalThis.__openResolvers.shift()({ email: { id: "m-agg", accountId: "acc1", textBody: "late" }, threadMessages: [] });
      await pAgg;

      // 4b. rememberSelection off-mail view while pending
      state.allInbox = false;
      const pOffMail = startPendingOpen("m-off");
      state.view = "calendar";
      rememberSelection("acc2");
      if (reader.getAttribute("aria-busy") === "true" || reader.querySelector(":scope > .body-pending")) {
        throw new Error("rememberSelection off-mail left #reader pending spinner stuck");
      }
      globalThis.__openResolvers.shift()({ email: { id: "m-off", accountId: "acc1", textBody: "late" }, threadMessages: [] });
      await pOffMail;

      // 4c. restoreReaderHistoryEntry sameView while pending
      state.view = "mail";
      state.accountId = "acc1";
      state.folderId = "INBOX";
      state.allInbox = false;
      const pHist = startPendingOpen("m-hist");
      const histCall = restoreReaderHistoryEntry({
        id: "m-missing", accountId: "acc1", mailboxId: "acc1", folderId: "INBOX",
        aggregate: "", scope: currentMailListScope(), offset: 0,
        listFilter: "", listScroll: 0, readerScroll: 0, selectedIds: [], anchor: "",
        listSort: state.listSort, query: "", searchAccountId: "acc1", searchFolderId: "INBOX",
        searchDateRange: null, toMeOnly: false, bodyEpoch: 1,
      });
      if (reader.getAttribute("aria-busy") === "true" || reader.querySelector(":scope > .body-pending")) {
        throw new Error("restoreReaderHistoryEntry(sameView) did not clear prior #reader pending spinner");
      }
      globalThis.__openResolvers.shift()({ email: { id: "m-hist", accountId: "acc1", textBody: "late" }, threadMessages: [] });
      globalThis.__openResolvers.shift()({ email: null });
      await Promise.allSettled([pHist, histCall]);
      if (reader.getAttribute("aria-busy") === "true" || reader.querySelector(":scope > .body-pending")) {
        throw new Error("restoreReaderHistoryEntry failure left #reader pending spinner stuck");
      }
    })()`);
  } finally {
    h.dom.window.close();
  }
}

async function testW3aImmediateModalAndSkillsSpinners() {
  const h = bootJsdomHarness({ stubVacation: false });
  try {
    await h.run(`(async () => {
      state.accounts = [
        { id: "acc1", email: "a@example.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } },
      ];
      state.accountId = "acc1";
      state.folderId = "INBOX";
      state.view = "mail";
      wire();

      const gates = {};
      const hold = (key) => new Promise((resolve) => { gates[key] = resolve; });
      call = async (ch) => {
        if (ch === "mail:vacationGet") return hold("ooo");
        if (ch === "mail:dsnRedraft") return hold("dsn");
        if (ch === "mail:googleOauthStatus") return hold("setup");
        if (ch === "emailBrain:getSkills") return hold("skillsHome");
        if (ch === "emailBrain:getLibrarySkills") return hold("skillsLib");
        if (ch === "mail:listFolderCapabilities") return { backend: "imap", folders: [] };
        return {};
      };

      // 1. #mail-ooo-dialog mounts immediate spinner and clears on settle & close
      const oooDialog = document.getElementById("mail-ooo-dialog");
      oooDialog.showModal();
      const pOoo = refreshMailVacation(true);
      if (!oooDialog.querySelector(".dialog-body > .page-busy .page-busy-spin")) {
        throw new Error("expected immediate spinner inside #mail-ooo-dialog");
      }
      gates.ooo({ accountId: "acc1", supported: true, settings: { mode: "disabled" } });
      await pOoo;
      if (oooDialog.querySelector(".dialog-body > .page-busy")) {
        throw new Error("#mail-ooo-dialog spinner must clear after settle");
      }
      oooDialog.close();

      // 2. #dsn-redraft mounts immediate spinner on open and clears on close
      const pDsn = openDsnRedraft({ id: "m-dsn", accountId: "acc1", bodyEpoch: 1, dsnRedraftAvailable: true });
      const dsnForm = document.getElementById("dsn-redraft-form");
      if (!dsnForm.querySelector(":scope > .page-busy .page-busy-spin")) {
        throw new Error("expected immediate spinner inside #dsn-redraft-form");
      }
      document.getElementById("dsn-redraft").close();
      if (dsnForm.querySelector(":scope > .page-busy")) {
        throw new Error("#dsn-redraft-form spinner must clear on close");
      }
      gates.dsn({ review: null });
      await pDsn;

      // 3. #setup-guide mounts immediate spinner on .setup-guide-card and clears on settle
      setupProgress = { status: "active", step: 0, accountId: "acc1" };
      const setupDialog = document.getElementById("setup-guide");
      setupDialog.showModal();
      const pSetup = paintSetupGuide();
      const setupCard = setupDialog.querySelector(".setup-guide-card");
      if (!setupCard.querySelector(":scope > .page-busy .page-busy-spin")) {
        throw new Error("expected immediate spinner inside #setup-guide .setup-guide-card");
      }
      gates.setup({ ready: true });
      await pSetup;
      if (setupCard.querySelector(":scope > .page-busy")) {
        throw new Error("#setup-guide spinner must clear after check completes");
      }
      setupDialog.close();

      // 4. #brain-skills mounts immediate spinner and clears on settle
      const pSkills = loadBrainSkills();
      const brainSkills = document.getElementById("brain-skills");
      if (!brainSkills.querySelector(":scope > .page-busy .page-busy-spin")) {
        throw new Error("expected immediate spinner inside #brain-skills");
      }
      gates.skillsHome([]);
      await new Promise((r) => setTimeout(r, 0));
      gates.skillsLib([]);
      await pSkills;
      if (brainSkills.querySelector(":scope > .page-busy")) {
        throw new Error("#brain-skills spinner must clear after skills load");
      }

      // 5. #local-transfer mounts immediate spinner when session.loading is true and clears on close
      const transferDialog = document.getElementById("local-transfer");
      transferDialog.showModal();
      localTransfer = {
        messages: [{ id: "m1", accountId: "acc1", folderId: "INBOX", subject: "S" }],
        mode: "copy",
        current: () => true,
        generation: 1,
        loading: true,
        running: false,
        finished: false,
        destination: { accountId: "acc1" },
      };
      paintLocalTransferMode();
      const transferForm = document.getElementById("local-transfer-form");
      if (!transferForm.querySelector(":scope > .page-busy .page-busy-spin")) {
        throw new Error("expected immediate spinner inside #local-transfer-form");
      }
      localTransfer.loading = false;
      paintLocalTransferMode();
      if (transferForm.querySelector(":scope > .page-busy")) {
        throw new Error("#local-transfer-form spinner must clear when loading ends");
      }
      transferDialog.close();
      localTransfer = null;

      // 6. #settings .fold-loading mounts synchronously before afterPaint resolves
      const settingsDialog = document.getElementById("settings");
      settingsDialog.showModal();
      const aiFold = document.querySelector('#settings .fold[data-fold="ai"]');
      aiFold.classList.add("is-open");
      settingsFoldLoaded.clear();
      settingsFoldPending.clear();
      const origAfterPaint = afterPaint;
      afterPaint = () => {};
      try {
        loadSettingsFold("ai");
        if (!aiFold.querySelector(".fold-panel > .fold-loading .fold-loading-spin")) {
          throw new Error("expected immediate .fold-loading spinner inside #settings AI fold");
        }
      } finally {
        afterPaint = origAfterPaint;
        settingsFoldPending.clear();
        clearSettingsFoldLoadingIfIdle("ai");
        settingsDialog.close();
      }
    })()`);
  } finally {
    h.dom.window.close();
  }
}

async function runOfflineTests() {
  await testBug1MailTemplatesLeaveClear();
  await testBug2LoadInboxRulesMismatch();
  await testBug3ReadScheduledConcurrent();
  await testClue4InvalidateReaderOpenCallers();
  await testW3aImmediateModalAndSkillsSpinners();
  console.log("r14-w1a-spinner-stuck-fixes-ok (5/5 JSDOM checks verified)");
}

function findChrome() {
  return resolveChromiumExecutable({ required: false }) || null;
}

function startStaticServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const cleanUrl = decodeURIComponent((req.url || "/").split("?")[0]);
      if (cleanUrl === "/favicon.ico") {
        res.writeHead(204).end();
        return;
      }
      if (cleanUrl === "/renderer/features-catalog.js" && !fs.existsSync(path.join(root, "renderer", "features-catalog.js"))) {
        res.writeHead(200, { "Content-Type": "text/javascript; charset=utf-8" }).end("");
        return;
      }
      const rel = cleanUrl === "/" ? "renderer/index.html" : cleanUrl.replace(/^\/+/, "");
      const target = path.resolve(root, rel);
      if (!target.startsWith(root + path.sep) && target !== root) {
        res.writeHead(403).end("Forbidden");
        return;
      }
      fs.readFile(target, (err, body) => {
        if (err) {
          res.writeHead(404).end("Not found");
          return;
        }
        res.writeHead(200, { "Content-Type": contentTypeFor(target) }).end(body);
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
  const session = launchCdpBrowser({
    executablePath: chromePath,
    args: [
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--remote-debugging-port=0",
      "about:blank",
    ],
    profilePrefix: "morrow-cdp-r14w1a-",
    spawnOptions: { stdio: ["ignore", "pipe", "pipe"] },
  });
  const { chrome, userDataDir } = session;
  let ws = null;
  try {
    const wsUrl = await waitForDevToolsUrl({ child: chrome, userDataDir, timeoutMs: 15000 });

    const targetRes = await fetch(`${wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "")}/json/new?about:blank`, { method: "PUT" });
    const target = await targetRes.json();
    ws = new WebSocket(target.webSocketDebuggerUrl);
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
  return { session, chrome, ws, userDataDir, cdp, evalPage, errors };
  } catch (err) {
    try { ws?.close(); } catch {}
    await session.close();
    throw err;
  }
}

async function runCdpTests() {
  const chromePath = findChrome();
  if (!chromePath) throw new Error("Headless Chrome binary not found for --cdp run");
  const { server, baseUrl } = await startStaticServer();
  let session, ws;
  const cleanup = async () => {
    try { ws?.close(); } catch {}
    try { server.close(); } catch {}
    try { await session?.close(); } catch {}
  };
  let cdp, evalPage, errors;
  try {
    ({ session, ws, cdp, evalPage, errors } = await connectCdp(chromePath));
  } catch (err) {
    await cleanup();
    throw err;
  }

  try {
    await cdp("Emulation.setDeviceMetricsOverride", { width: 1280, height: 860, deviceScaleFactor: 1, mobile: false });
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        window.__hold = {};
        window.morrow = {
          on() {},
          removeListener() {},
          invoke: async (ch, p = {}) => {
            if (ch === "mail:listAccounts") {
              return {
                success: true,
                data: [
                  { id: "a1", email: "a1@example.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", total: 1 }], more: [] } },
                  { id: "a2", email: "a2@example.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", total: 0 }], more: [] } },
                ],
              };
            }
            if (ch === "mail:listFromCache") return { success: true, data: { emails: [{ id: "m1", accountId: "a1", folderId: "INBOX", subject: "Pending msg", bodyComplete: false, hasBody: false }], total: 1, initialSyncDone: true } };
            if (ch === "mail:openEmail") {
              if (window.__hold.open) return new Promise((resolve) => { window.__hold.openResolve = resolve; });
              return { success: true, data: { email: { id: p.emailId, accountId: p.accountId || "a1", folderId: "INBOX", subject: "Pending msg", textBody: "Body", bodyComplete: true, bodyEpoch: 1 }, threadMessages: [] } };
            }
            if (ch === "mail:listTemplates") {
              if (window.__hold.tpl) return new Promise((resolve) => { (window.__hold.tplResolvers ||= []).push(resolve); });
              return { success: true, data: [{ id: "tpl1", name: "Template One", subject: "Sub", htmlBody: "<p>Hi</p>" }] };
            }
            if (ch === "mail:listInboxRules") {
              return { success: true, data: { accountId: "wrong-acc", backend: "imap", api: true, rules: [], destinations: [] } };
            }
            if (ch === "mail:listScheduled") {
              if (window.__hold.sched) return new Promise((resolve) => { (window.__hold.schedResolvers ||= []).push(resolve); });
              return { success: true, data: { rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false } };
            }
            if (ch === "mail:takeNotificationTarget") return { success: true, data: null };
            if (ch === "mail:listSnoozed" || ch === "mail:localFolders") return { success: true, data: [] };
            if (ch === "morrow:configGetMailView") return { layout: "right" };
            if (ch === "morrow:configGetTheme") return "light";
            if (ch === "morrow:configGetAccent") return "#193C34";
            return { success: true, data: null };
          },
        };
      })()`,
    });

    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
    await evalPage(`new Promise((resolve, reject) => {
      const deadline = Date.now() + 8000;
      const check = () => {
        if (document.getElementById("rail-templates") && window.morrowMailTemplates && typeof showPrimary === "function") return resolve(true);
        if (Date.now() > deadline) return reject(new Error("index.html did not boot in CDP"));
        setTimeout(check, 20);
      };
      check();
    })`);

    const result = await evalPage(`(async () => {
      // 1. Templates switch-away clears spinner immediately and reloading restores rows
      window.__hold.tpl = true;
      document.getElementById("rail-templates").click();
      const tplSpinnerWhileLoading = !!document.querySelector("#templates-list > li.body-pending");
      document.getElementById("rail-mail").click();
      const tplSpinnerAfterLeave = !!document.querySelector("#templates-list > li.body-pending");
      window.__hold.tpl = false;
      (window.__hold.tplResolvers || []).forEach((r) => r({ success: true, data: [{ id: "tpl0", name: "Stale", subject: "S", htmlBody: "<p>S</p>" }] }));
      await new Promise((r) => setTimeout(r, 20));
      showPrimary("templates", "templates-panel");
      await window.morrowMailTemplates.refresh();
      const tplCountAfterReturn = document.querySelectorAll("#templates-list button").length;
      const tplSpinnerAfterReturn = !!document.querySelector("#templates-list > li.body-pending");

      // 2. loadInboxRules mismatch throws and clears spinner
      showPrimary("brain", "brain");
      showBrainPane("rules");
      await new Promise((r) => setTimeout(r, 30));
      const rulesSpinnerAfterMismatch = !!document.querySelector("#inbox-rules-list > .body-pending");
      const rulesNote = document.getElementById("inbox-rules-note")?.textContent || "";

      // 3. readScheduled concurrent includeRows:false clears #scheduled spinner
      showPrimary("mail", "shell");
      scheduledRecords = [];
      openDialog("scheduled-dialog");
      window.__hold.sched = true;
      const pRows = readScheduled({ outbox: false, includeRows: true, offset: 0, selectedId: "" });
      const schedSpinnerWhileLoading = !!document.querySelector("#scheduled > .scheduled-pending-item")
        && document.getElementById("scheduled").getAttribute("aria-busy") === "true";
      const pSummary = readScheduled({ outbox: false, includeRows: false, offset: 0, selectedId: "" });
      window.__hold.sched = false;
      window.__hold.schedResolvers[1]({ success: true, data: { rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false } });
      await pSummary;
      window.__hold.schedResolvers[0]({ success: true, data: { rows: [], outboxTotal: 0, reviewCount: 0, hasMore: false } });
      await pRows;
      const schedSpinnerAfterSettle = !!document.querySelector("#scheduled > .scheduled-pending-item")
        || document.getElementById("scheduled").getAttribute("aria-busy") === "true";
      document.getElementById("scheduled-dialog").close();

      // 4. invalidateReaderOpen caller (selectAggregateMail staying && !state.email) clears #reader spinner
      state.allInbox = true;
      state.allInboxUnreadOnly = false;
      state.allInboxFolder = "inbox";
      state.email = null;
      state.emails = [{ id: "m1", accountId: "a1", folderId: "INBOX", subject: "Pending msg", bodyComplete: false, hasBody: false }];
      window.__hold.open = true;
      const pOpen = openMessage("m1", true);
      const readerBusyWhileLoading = document.getElementById("reader").getAttribute("aria-busy") === "true"
        && !!document.querySelector("#reader > .body-pending");
      await selectAggregateMail("unread");
      const readerBusyAfterAggregate = document.getElementById("reader").getAttribute("aria-busy") === "true"
        || !!document.querySelector("#reader > .body-pending");
      window.__hold.open = false;
      window.__hold.openResolve({ success: true, data: { email: { id: "m1", accountId: "a1", folderId: "INBOX", subject: "Pending msg", textBody: "Body", bodyComplete: true }, threadMessages: [] } });
      await pOpen;

      return {
        tplSpinnerWhileLoading,
        tplSpinnerAfterLeave,
        tplCountAfterReturn,
        tplSpinnerAfterReturn,
        rulesSpinnerAfterMismatch,
        rulesNote,
        schedSpinnerWhileLoading,
        schedSpinnerAfterSettle,
        readerBusyWhileLoading,
        readerBusyAfterAggregate,
      };
    })()`);

    assert.equal(result.tplSpinnerWhileLoading, true);
    assert.equal(result.tplSpinnerAfterLeave, false);
    assert.equal(result.tplCountAfterReturn, 1);
    assert.equal(result.tplSpinnerAfterReturn, false);
    assert.equal(result.rulesSpinnerAfterMismatch, false);
    assert.match(result.rulesNote, /did not match/);
    assert.equal(result.schedSpinnerWhileLoading, true);
    assert.equal(result.schedSpinnerAfterSettle, false);
    assert.equal(result.readerBusyWhileLoading, true);
    assert.equal(result.readerBusyAfterAggregate, false);
    assert.deepEqual(errors, [], `Unexpected Chromium console/runtime errors: ${errors.join("; ")}`);
    console.log("cdp-r14-w1a-spinner-stuck-fixes-ok");
  } finally {
    await cleanup();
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
