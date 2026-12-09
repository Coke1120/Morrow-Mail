// Synthetic IPC and JSDOM regressions for W1-S2-HF (refresh finally, list refresh, reader/search/address UX).
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const tick = () => new Promise((resolve) => setImmediate(resolve));

function createShellFixture() {
  const root = path.resolve(__dirname, "../renderer");
  const dom = new JSDOM(fs.readFileSync(path.join(root, "index.html"), "utf8"), {
    url: "https://fixture.invalid",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  const { window } = dom;
  const { document } = window;
  const timers = new Map();
  let serial = 0;
  const consoleErrors = [];
  window.console = {
    ...console,
    error: (...args) => {
      consoleErrors.push(args.map(String).join(" "));
    },
  };
  window.morrow = { on() {}, invoke: async () => null };
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.setTimeout = (fn, delay) => {
    const id = ++serial;
    timers.set(id, { fn, delay });
    return id;
  };
  window.clearTimeout = (id) => timers.delete(id);
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => dialog.setAttribute("open", "");
    dialog.close = () => {
      dialog.removeAttribute("open");
      dialog.dispatchEvent(new window.Event("close"));
    };
  }
  const context = dom.getInternalVMContext();
  const run = (code) => vm.runInContext(code, context);
  const { readScriptManifest, scriptsForRole } = require("../renderer/window-scripts");
  for (const file of scriptsForRole("main", readScriptManifest(document))) {
    if (file === "./app.js" || file === "./motion.bundle.js") continue;
    run(fs.readFileSync(path.resolve(root, file), "utf8"));
  }
  run(fs.readFileSync(path.join(root, "app.js"), "utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ""));

  const flush = async (delay) => {
    for (const [id, item] of [...timers]) {
      if (delay === undefined || item.delay === delay) {
        timers.delete(id);
        item.fn();
      }
    }
    await tick();
  };

  return {
    dom,
    window,
    document,
    run,
    flush,
    consoleErrors,
    close: () => dom.window.close(),
  };
}

async function run() {
  const f = createShellFixture();
  try {
    f.run(`
      wire();
      state.view = 'mail';
      state.accounts = [
        {
          id: 'alpha',
          email: 'alpha@fixture.invalid',
          platform: 'imap',
          folders: {
            primary: [
              { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 1, totalCount: 1 },
              { id: '__morrow_unread__', name: 'Unread', wellKnownName: 'unread', type: 'virtual', view: { unread: true }, totalCount: 1 },
              { id: '__morrow_starred__', name: 'Starred', wellKnownName: 'starred', type: 'virtual', view: { flagged: true }, totalCount: 0 }
            ],
            more: [{ id: 'Archive', name: 'Archive', unreadCount: 0, totalCount: 0 }]
          }
        },
        {
          id: 'beta',
          email: 'beta@fixture.invalid',
          platform: 'imap',
          folders: {
            primary: [
              { id: 'INBOX', name: 'Inbox', wellKnownName: 'inbox', unreadCount: 0, totalCount: 0 }
            ],
            more: []
          }
        }
      ];
      state.accountId = 'alpha';
      state.folderId = 'INBOX';
      state.allInbox = false;
      offerChangelog = async () => {};
      refreshMailVacation = () => {};
      globalThis.calls = [];
      globalThis.networkQueue = [];
      globalThis.listCacheQueue = [];
      globalThis.searchQueue = [];
      call = async (channel, params) => {
        calls.push({ channel, params });
        if (channel === 'mail:listAccounts') return state.accounts;
        if (channel === 'mail:listFromNetwork') {
          if (networkQueue.length) return await networkQueue.shift()();
          return { emails: [], total: 0, initialSyncDone: true };
        }
        if (channel === 'mail:listFromCache') {
          if (listCacheQueue.length) return await listCacheQueue.shift()();
          return { emails: [], total: 0, initialSyncDone: true };
        }
        if (channel === 'mail:searchLocal') {
          if (searchQueue.length) return await searchQueue.shift()();
          return [];
        }
        if (channel === 'mail:fetchAttachmentBytes') return { bytes: new Uint8Array([1, 2, 3]) };
        return [];
      };
      renderAccounts();
      paintSyncControl();
    `);

    // 1. NEW-P0-02 + Z3-05: refresh() without data.sync lands done and does not duplicate "Fetching mail".
    f.run("debugLines.length = 0; networkQueue.push(async () => ({ emails: [], total: 0 }));");
    await f.run("refresh()");
    assert.equal(f.document.getElementById("refresh").disabled, false);
    assert.equal(f.document.getElementById("refresh").getAttribute("aria-busy"), "false");
    assert.equal(f.run("currentFolderSync()?.state"), "done");
    assert.ok(f.run("currentFolderSync()?.lastSuccessAt > 0"));
    assert.equal(f.run("debugLines.filter(l => l.text.includes('Fetching mail')).length"), 1);

    // 2. data.sync with state: "error" surfaces Sync failed and re-enables button.
    f.run("networkQueue.push(async () => ({ emails: [], total: 0, sync: { state: 'error', lastError: 'IMAP auth failed' } }));");
    await f.run("refresh()");
    assert.equal(f.document.getElementById("refresh").disabled, false);
    assert.equal(f.document.getElementById("refresh").getAttribute("aria-busy"), "false");
    assert.equal(f.document.getElementById("sync-label").textContent, "Sync failed");
    assert.match(f.document.getElementById("refresh").getAttribute("aria-label"), /IMAP auth failed/);

    // 3. data.sync still stuck on "syncing" is normalized to "done".
    f.run("networkQueue.push(async () => ({ emails: [], total: 0, sync: { state: 'syncing', phase: 'fetching' } }));");
    await f.run("refresh()");
    assert.equal(f.document.getElementById("refresh").disabled, false);
    assert.equal(f.run("currentFolderSync()?.state"), "done");

    // 4. Folder switch mid-sync + rejection: catch scopes error to targetScope without polluting switched folder.
    f.run(`
      let rejectPending;
      networkQueue.push(() => new Promise((_, reject) => { rejectPending = reject; }));
      globalThis.pendingRefresh = refresh();
      globalThis.rejectPending = rejectPending;
    `);
    assert.equal(f.document.getElementById("refresh").disabled, true);
    f.run("state.folderId = 'Archive'; paintSyncControl();");
    assert.equal(f.document.getElementById("refresh").disabled, false);
    f.run("rejectPending(new Error('Network dropped'));");
    await assert.rejects(f.run("pendingRefresh"), /Network dropped/);
    assert.equal(f.run("currentFolderSync()"), null);
    assert.equal(f.document.getElementById("refresh").disabled, false);
    assert.equal(f.run("state.syncScopes.get(JSON.stringify(['alpha', 'INBOX']))?.state"), "error");

    // 5. Folder switch mid-sync + success without data.sync: clears INBOX syncing cleanly.
    f.run(`
      state.folderId = 'INBOX';
      let resolvePending;
      networkQueue.push(() => new Promise((resolve) => { resolvePending = resolve; }));
      globalThis.pendingRefresh2 = refresh();
      globalThis.resolvePending = resolvePending;
      state.folderId = 'Archive';
      paintSyncControl();
      resolvePending({ emails: [], total: 0 });
    `);
    await f.run("pendingRefresh2");
    assert.equal(f.run("state.syncScopes.get(JSON.stringify(['alpha', 'INBOX']))?.state"), "done");
    assert.equal(f.document.getElementById("refresh").disabled, false);

    // 6. NEW-P1-09: accountFolderKey includes unread/total so loadAccounts(..., supplied) refreshes list,
    //    and mail:emailsUpdated refreshes current folder, All Account Mail, __morrow_unread__, __morrow_starred__.
    f.run(`
      state.folderId = 'INBOX';
      calls.length = 0;
    `);
    await f.run("loadAccounts(undefined, state.accounts)");
    const baselineLoads = f.run("calls.filter(c => c.channel === 'mail:listFromCache').length");
    f.run("state.accounts[0].folders.primary[0].unreadCount = 2; state.accounts[0].folders.primary[0].totalCount = 2;");
    await f.run("loadAccounts(undefined, state.accounts)");
    assert.equal(f.run("calls.filter(c => c.channel === 'mail:listFromCache').length"), baselineLoads + 1);

    // Also test legacy/short `unread`/`total` keys.
    const key1 = f.run("accountFolderKey({ id: 'x', folders: { primary: [{ id: 'INBOX', name: 'Inbox', unread: 1, total: 5 }], more: [] } })");
    const key2 = f.run("accountFolderKey({ id: 'x', folders: { primary: [{ id: 'INBOX', name: 'Inbox', unread: 2, total: 6 }], more: [] } })");
    assert.notEqual(key1, key2);

    // Current folder (case-insensitive INBOX), All Account Mail, __morrow_unread__, __morrow_starred__
    for (const setup of [
      "state.allInbox = false; state.accountId = 'alpha'; state.folderId = 'INBOX'; onEmailsUpdated({ accountId: 'alpha', folderId: 'inbox' });",
      "state.allInbox = true; state.allInboxUnreadOnly = false; state.allInboxStarredOnly = false; onEmailsUpdated({ accountId: 'beta', folderId: 'INBOX' });",
      "state.allInbox = false; state.accountId = 'alpha'; state.folderId = '__morrow_unread__'; onEmailsUpdated({ accountId: 'alpha', folderId: 'INBOX' });",
      "state.allInbox = false; state.accountId = 'alpha'; state.folderId = '__morrow_starred__'; onEmailsUpdated({ accountId: 'alpha', folderId: 'INBOX' });",
    ]) {
      const before = f.run("calls.filter(c => c.channel === 'mail:listFromCache').length");
      f.run(setup);
      await f.flush(150);
      assert.equal(f.run("calls.filter(c => c.channel === 'mail:listFromCache').length"), before + 1, setup);
    }

    // 7. Z3-01: previewAttachment passes email.accountId for PDF previews.
    f.run("state.allInbox = false; state.accountId = 'alpha'; state.folderId = 'INBOX'; calls.length = 0;");
    f.run("void previewAttachment({ id: 'msg-pdf', accountId: 'beta', from: 'Sender <s@fixture.invalid>' }, { id: 'att-1', filename: 'doc.pdf', mimeType: 'application/pdf' });");
    await tick();
    const fetchCall = f.run("calls.find(c => c.channel === 'mail:fetchAttachmentBytes')");
    assert.equal(fetchCall?.params?.accountId, "beta");

    // 8. Z3-02: selectFolder captures mailboxNavigationGen and ignores stale loadList(true).
    f.run(`
      calls.length = 0;
      let finishCache;
      listCacheQueue.push(() => new Promise((resolve) => { finishCache = resolve; }));
      globalThis.staleSelect = selectFolder('alpha', 'INBOX');
      globalThis.finishCache = finishCache;
      ++mailboxNavigationGen;
      finishCache({ emails: [], total: 0, initialSyncDone: true });
    `);
    await f.run("staleSelect");
    assert.equal(f.run("calls.filter(c => c.channel === 'mail:listFromNetwork').length"), 0);

    // 9. Z3-03: onShellKey ignores ArrowDown/ArrowUp inside #reader so native scrolling works.
    f.run(`
      state.emails = [{ id: 'm1', accountId: 'alpha', subject: 'A', from: 'a@fixture.invalid', date: '2026-12-09T00:00:00Z' },
                      { id: 'm2', accountId: 'alpha', subject: 'B', from: 'b@fixture.invalid', date: '2026-12-09T00:01:00Z' }];
      state.listTotal = 2;
      renderList();
      const reader = document.getElementById('reader');
      let readerPrevented = false;
      onShellKey({ key: 'ArrowDown', target: reader, preventDefault() { readerPrevented = true; } });
      globalThis.readerPrevented = readerPrevented;
      let listPrevented = false;
      onShellKey({ key: 'ArrowDown', target: document.getElementById('message-list'), preventDefault() { listPrevented = true; } });
      globalThis.listPrevented = listPrevented;
    `);
    assert.equal(f.run("readerPrevented"), false);
    assert.equal(f.run("listPrevented"), true);

    // 10. Z3-04: search loading state and search error state (not fake empty).
    f.run(`
      let rejectSearch;
      searchQueue.push(() => new Promise((_, reject) => { rejectSearch = reject; }));
      $("search-query").value = 'invoice';
      globalThis.pendingSearch = applySearch();
      globalThis.rejectSearch = rejectSearch;
    `);
    assert.equal(f.document.querySelector("#message-list .empty")?.textContent, "Searching downloaded mail…");
    f.run("rejectSearch(new Error('Index unavailable'));");
    await f.run("pendingSearch");
    assert.match(f.document.querySelector("#message-list .empty")?.textContent || "", /Could not search downloaded mail\..*Index unavailable/);
    assert.doesNotMatch(f.document.querySelector("#message-list .empty")?.textContent || "", /No downloaded messages match/);

    // 11. BUG-07 (JS): addressRows takes the last paired <...>.
    const parsed = f.run(`addressRows('"Spoof <fake@evil.invalid>" <real@example.com>')`);
    assert.equal(parsed.length, 1);
    assert.equal(parsed[0].addr, "real@example.com");

    assert.deepEqual(f.consoleErrors, []);
    console.log("sync-and-reader-ux-ok");
  } finally {
    f.close();
  }
}

module.exports = { run };
if (require.main === module) {
  run().catch((error) => {
    console.error(error);
    process.exitCode = 1;
  });
}
