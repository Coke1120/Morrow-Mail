"use strict";
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function loadAppJsWithoutAutoBoot() {
  return fs
    .readFileSync(path.join(root, "renderer", "app.js"), "utf8")
    .replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
}

function bootHarness(url = "https://fixture.invalid/") {
  const html = fs.readFileSync(path.join(root, "renderer", "index.html"), "utf8");
  const dom = new JSDOM(html, { url, pretendToBeVisual: true, runScripts: "outside-only" });
  const win = dom.window;
  win.HTMLElement.prototype.scrollIntoView = () => {};
  win.HTMLElement.prototype.getClientRects = () => [{ left: 0, top: 0, right: 120, bottom: 20, width: 120, height: 20 }];
  win.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} };
  win.requestAnimationFrame = (cb) => { cb(); return 1; };
  win.cancelAnimationFrame = () => {};
  if (!win.HTMLDialogElement.prototype.showModal) {
    win.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    win.HTMLDialogElement.prototype.close = function () { this.open = false; this.dispatchEvent(new win.Event("close")); };
  }
  const ctx = dom.getInternalVMContext();
  win.morrowDisplayFormat = require(path.join(root, "shared", "display-format"));
  win.morrowComposePolicy = require(path.join(root, "shared", "compose-policy"));
  win.morrowMailContextOwner = require(path.join(root, "shared", "mail-context-owner"));
  win.morrowMailColumns = require(path.join(root, "shared", "mail-columns"));
  for (const script of ["mail-html-sanitizer", "compose-format", "reader-find"]) {
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", `${script}.js`), "utf8"), ctx);
  }
  vm.runInContext(loadAppJsWithoutAutoBoot(), ctx);
  vm.runInContext(`
    if (typeof refreshMailVacation === "function") refreshMailVacation = async () => {};
    state.accounts = [
      {
        id: "acc-a",
        email: "alpha@example.test",
        platform: "imap",
        folders: [
          { id: "INBOX", name: "Inbox" },
          { id: "Sent", name: "Sent" },
        ],
      },
      {
        id: "acc-b",
        email: "beta@example.test",
        platform: "imap",
        folders: [
          { id: "INBOX", name: "Inbox" },
        ],
      },
    ];
    state.view = "mail";
    state.allInbox = false;
    state.outbox = false;
    state.accountId = "acc-a";
    state.folderId = "INBOX";
    state.listOffset = 0;
    state.busy = false;
    globalThis.__loadAccountsCalls = 0;
    loadAccounts = async () => {
      globalThis.__loadAccountsCalls += 1;
      return true;
    };
  `, ctx);
  return { dom, win, doc: win.document, run: (code) => vm.runInContext(code, ctx) };
}

async function testStaleRefreshSuccessAfterAccountSwitch() {
  const h = bootHarness();
  try {
    h.run(`
      globalThis.__deferred = null;
      call = (channel) => {
        if (channel === "mail:listFromNetwork") {
          return new Promise((resolve, reject) => {
            globalThis.__deferred = { resolve, reject };
          });
        }
        return Promise.resolve({});
      };
    `);

    const p = h.run(`guard(refresh)`);
    assert.equal(h.run(`refreshButtonActive`), 1, "refresh should mark button active while in flight");

    // Switch to another account before mail:listFromNetwork settles.
    h.run(`
      mailboxNavigationGen += 1;
      state.accountId = "acc-b";
      state.folderId = "INBOX";
      state.emails = [{ id: "b-1", accountId: "acc-b", folderId: "INBOX", subject: "Beta mail" }];
      showStatus("Switched to Beta.");
    `);

    h.run(`globalThis.__deferred.resolve({ sync: { state: "done", lastSuccessAt: Date.now() } })`);
    await p;

    assert.equal(h.run(`globalThis.__loadAccountsCalls`), 0, "stale refresh success must not call loadAccounts()");
    assert.equal(h.run(`state.accountId`), "acc-b", "current account must remain unchanged");
    assert.equal(h.run(`state.emails[0].id`), "b-1", "current message list must remain untouched");
    assert.equal(h.doc.getElementById("status").textContent, "Switched to Beta.", "status bar must not be overwritten");
    assert.equal(h.doc.getElementById("status").classList.contains("error"), false, "status bar must not show error");
    assert.equal(h.run(`refreshButtonActive`), 0, "refreshButtonActive must clean up to 0");
    assert.equal(h.run(`state.busy`), false, "guard state.busy must clean up to false");
    assert.equal(
      h.run(`state.syncScopes.get(JSON.stringify(["acc-a", "INBOX"]))?.state`),
      "done",
      "old scope sync status should still settle to done"
    );
  } finally {
    h.dom.window.close();
  }
}

async function testStaleRefreshFailureAfterFolderSwitch() {
  const h = bootHarness();
  try {
    h.run(`
      globalThis.__deferred = null;
      call = (channel) => {
        if (channel === "mail:listFromNetwork") {
          return new Promise((resolve, reject) => {
            globalThis.__deferred = { resolve, reject };
          });
        }
        return Promise.resolve({});
      };
    `);

    const p = h.run(`guard(refresh)`);

    // Switch folder while refresh is in flight.
    h.run(`
      mailboxNavigationGen += 1;
      state.folderId = "Sent";
      showStatus("Viewing Sent.");
    `);

    h.run(`globalThis.__deferred.reject(new Error("IMAP timeout on INBOX"))`);
    await p;

    assert.equal(h.run(`globalThis.__loadAccountsCalls`), 0, "failed stale refresh must not call loadAccounts()");
    assert.equal(h.doc.getElementById("status").textContent, "Viewing Sent.", "stale refresh failure must not overwrite status bar");
    assert.equal(h.doc.getElementById("status").classList.contains("error"), false, "stale refresh failure must not set error status");
    assert.equal(h.run(`refreshButtonActive`), 0, "refreshButtonActive must clean up to 0");
    assert.equal(h.run(`state.busy`), false, "guard state.busy must clean up to false");
    assert.equal(
      h.run(`state.syncScopes.get(JSON.stringify(["acc-a", "INBOX"]))?.state`),
      "error",
      "old scope should record error without polluting new folder status"
    );
  } finally {
    h.dom.window.close();
  }
}

async function testStaleRefreshAfterLeavingMailView() {
  const h = bootHarness();
  try {
    h.run(`
      globalThis.__deferred = [];
      call = (channel) => {
        if (channel === "mail:listFromNetwork") {
          return new Promise((resolve, reject) => {
            globalThis.__deferred.push({ resolve, reject });
          });
        }
        return Promise.resolve({});
      };
    `);

    // 1) Failure after switching to Calendar view (mailboxNavigationGen unchanged).
    const pFail = h.run(`guard(refresh)`);
    h.run(`
      state.view = "calendar";
      showStatus("Calendar loaded.");
    `);
    h.run(`globalThis.__deferred[0].reject(new Error("Old mailbox error"))`);
    await pFail;

    assert.equal(h.doc.getElementById("status").textContent, "Calendar loaded.", "leaving mail view must suppress stale refresh error status");
    assert.equal(h.doc.getElementById("status").classList.contains("error"), false, "leaving mail view must not mark status as error");
    assert.equal(h.run(`refreshButtonActive`), 0, "refreshButtonActive must clean up after view-leave failure");
    assert.equal(h.run(`state.busy`), false, "guard state.busy must clean up after view-leave failure");

    // 2) Success after switching to Calendar view must not call loadAccounts().
    h.run(`state.view = "mail";`);
    const pSuccess = h.run(`guard(refresh)`);
    h.run(`state.view = "calendar";`);
    h.run(`globalThis.__deferred[1].resolve({ sync: { state: "done", lastSuccessAt: Date.now() } })`);
    await pSuccess;

    assert.equal(h.run(`globalThis.__loadAccountsCalls`), 0, "leaving mail view must prevent stale refresh from calling loadAccounts()");
    assert.equal(h.run(`refreshButtonActive`), 0, "refreshButtonActive must clean up after view-leave success");
    assert.equal(h.run(`state.busy`), false, "guard state.busy must clean up after view-leave success");
  } finally {
    h.dom.window.close();
  }
}

async function testSameScopeRefreshSuccessAndFailureUnchanged() {
  const h = bootHarness();
  try {
    // 1) Same-scope success
    h.run(`
      call = (channel) => {
        if (channel === "mail:listFromNetwork") {
          return Promise.resolve({ sync: { state: "done", lastSuccessAt: Date.now() } });
        }
        return Promise.resolve({});
      };
    `);
    await h.run(`guard(refresh)`);
    assert.equal(h.run(`globalThis.__loadAccountsCalls`), 1, "same-scope refresh success must still call loadAccounts()");
    assert.equal(h.run(`refreshButtonActive`), 0, "refreshButtonActive must clean up after same-scope success");
    assert.equal(h.run(`state.busy`), false, "guard state.busy must clean up after same-scope success");
    assert.equal(
      h.run(`state.syncScopes.get(JSON.stringify(["acc-a", "INBOX"]))?.state`),
      "done",
      "same-scope refresh success must settle scope to done"
    );

    // 2) Same-scope failure
    h.run(`
      call = (channel) => {
        if (channel === "mail:listFromNetwork") {
          return Promise.reject(new Error("Mailbox unreachable"));
        }
        return Promise.resolve({});
      };
    `);
    await h.run(`guard(refresh)`);
    assert.equal(h.doc.getElementById("status").textContent, "Mailbox unreachable", "same-scope refresh failure must still surface error in status bar");
    assert.equal(h.doc.getElementById("status").classList.contains("error"), true, "same-scope refresh failure must mark status bar as error");
    assert.equal(h.run(`refreshButtonActive`), 0, "refreshButtonActive must clean up after same-scope failure");
    assert.equal(h.run(`state.busy`), false, "guard state.busy must clean up after same-scope failure");
    assert.equal(
      h.run(`state.syncScopes.get(JSON.stringify(["acc-a", "INBOX"]))?.state`),
      "error",
      "same-scope refresh failure must record error state"
    );
  } finally {
    h.dom.window.close();
  }
}

(async () => {
  await testStaleRefreshSuccessAfterAccountSwitch();
  await testStaleRefreshFailureAfterFolderSwitch();
  await testStaleRefreshAfterLeavingMailView();
  await testSameScopeRefreshSuccessAndFailureUnchanged();
  console.log("check-stale-refresh-guard: ok");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
