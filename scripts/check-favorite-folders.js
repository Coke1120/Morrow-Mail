// Offline unit and JSDOM renderer tests for Issue #751 (Favorite folders).
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");
const favs = require("../shared/favorite-folders");

const tick = () => new Promise((resolve) => setImmediate(resolve));

function createStorage(seed = {}) {
  const map = new Map(Object.entries(seed));
  return {
    getItem: (key) => (map.has(String(key)) ? map.get(String(key)) : null),
    setItem: (key, value) => map.set(String(key), String(value)),
    removeItem: (key) => map.delete(String(key)),
    clear: () => map.clear(),
    dump: () => Object.fromEntries(map.entries()),
  };
}

function createFixture(t, storageSeed = {}) {
  const root = path.resolve(__dirname, "../renderer");
  const storage = createStorage(storageSeed);
  const dom = new JSDOM(fs.readFileSync(path.join(root, "index.html"), "utf8"), {
    url: "https://fixture.invalid",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());
  const { window } = dom;
  const { document } = window;
  Object.defineProperty(window, "localStorage", { value: storage, configurable: true });
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.HTMLElement.prototype.getBoundingClientRect = () => ({ left: 10, top: 20, right: 210, bottom: 52, width: 200, height: 32 });
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => dialog.setAttribute("open", "");
    dialog.close = () => {
      dialog.removeAttribute("open");
      dialog.dispatchEvent(new window.Event("close"));
    };
  }
  const vmCtx = dom.getInternalVMContext();
  const run = (code) => vm.runInContext(code, vmCtx);
  const json = (code) => JSON.parse(run(`JSON.stringify(${code})`));
  const { readScriptManifest, scriptsForRole } = require("../renderer/window-scripts");
  for (const file of scriptsForRole("main", readScriptManifest(document))) {
    if (file === "./app.js" || file === "./motion.bundle.js") continue;
    run(fs.readFileSync(path.resolve(root, file), "utf8"));
  }
  run(fs.readFileSync(path.join(root, "app.js"), "utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, ""));
  run(`
    wire();
    state.view = "mail";
    state.prefs.accountExpanded = { alpha: true, beta: true, __morrow_local__: true };
    offerChangelog = async () => {};
    globalThis.ipcCalls = [];
    call = async (channel, params) => {
      ipcCalls.push({ channel, params });
      if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") {
        return { emails: [], total: 0, initialSyncDone: true };
      }
      if (channel === "mail:listSnoozed") return { records: [] };
      if (channel === "mail:vacationGet") return { supported: false };
      if (channel === "mail:getSyncStatus") return { state: "idle" };
      return {};
    };
    state.accounts = [
      {
        id: "alpha",
        email: "payroll@alpha.invalid",
        platform: "imap",
        delimiter: "/",
        folders: {
          primary: [
            { id: "INBOX", name: "INBOX", wellKnownName: "inbox", unreadCount: 3 },
            { id: "__morrow_unread__", name: "Unread", wellKnownName: "unread", type: "virtual" },
          ],
          more: [
            { id: "Projects", name: "Projects", type: "user", unreadCount: 0 },
            { id: "Projects/On Duty", name: "On Duty", providerId: "alpha-onduty-id", type: "user", unreadCount: 4 },
            { id: "Projects/Monthly Records", name: "Monthly Records", providerId: "alpha-monthly-id", type: "user", unreadCount: 1 },
          ],
        },
      },
      {
        id: "beta",
        email: "shared@beta.invalid",
        platform: "imap",
        imapSmtpProfile: "gmail",
        mailTransport: "gmail_api",
        delimiter: "/",
        folders: {
          primary: [
            { id: "INBOX", name: "INBOX", wellKnownName: "inbox", unreadCount: 1 },
          ],
          more: [
            { id: "On Duty", name: "On Duty", providerId: "beta-onduty-lbl", type: "user", unreadCount: 2 },
          ],
        },
      },
    ];
    state.localAccount = {
      id: LOCAL_ACCOUNT_ID,
      isLocal: true,
      name: "Local Folders",
      folders: {
        primary: [
          { id: "local-archive-1", name: "Archive", type: "local", system: true, unreadCount: 0 },
          { id: "local-custom-1", name: "Volunteer Notes", type: "local", system: false, unreadCount: 5 },
        ],
        more: [],
      },
    };
    state.accountId = "alpha";
    state.folderId = "INBOX";
    renderAccounts();
    ipcCalls.length = 0;
  `);
  return { window, document, run, json, storage, storageSeed: storage.dump };
}

test("favorite-folders module validates IDs, deduplicates, orders, and resolves disambiguated labels", () => {
  const storage = createStorage();
  let list = favs.pin([], { accountId: "a1", folderId: "f1" });
  list = favs.pin(list, { accountId: "a1", folderId: "f1" }); // dedupe
  list = favs.pin(list, { accountId: "__proto__", folderId: "bad" }); // rejected
  list = favs.pin(list, { accountId: "a2", folderId: "f2", providerId: "p2" });
  assert.equal(list.length, 2);
  assert.deepEqual(Object.keys(list[0]), ["accountId", "folderId"]);
  assert.deepEqual(Object.keys(list[1]), ["accountId", "folderId", "providerId"]);

  favs.write(storage, favs.move(list, 1, -1));
  const reloaded = favs.read(storage);
  assert.deepEqual(reloaded.map((row) => row.accountId), ["a2", "a1"]);

  const resolved = favs.resolve(reloaded, [
    { account: { id: "a1", email: "one@example.invalid" }, folders: [{ id: "f1", name: "Reports", unreadCount: 2 }] },
    { account: { id: "a2", email: "two@example.invalid" }, folders: [{ id: "f2-renamed", providerId: "p2", name: "Reports" }] },
  ]);
  assert.equal(resolved.length, 2);
  assert.equal(resolved[0].folderId, "f2-renamed");
  assert.equal(resolved[0].showMailbox, true);
  assert.equal(resolved[0].mailboxBadge, "two@example.invalid");
  assert.equal(resolved[1].showMailbox, true);
  assert.equal(resolved[1].mailboxBadge, "one@example.invalid");
});

test("pin same-named folders across two mailboxes plus a Local Folder, persist across restart, and activate via keyboard", async (t) => {
  const f = createFixture(t);

  // Pin alpha's "Projects/On Duty" via contextmenu
  const alphaFolderLine = f.document.querySelector('#folders button.folder[data-account-id="alpha"][data-folder-id="Projects/On Duty"]').closest(".folder-line");
  alphaFolderLine.dispatchEvent(new f.window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 20, clientY: 30 }));
  const pinAlpha = [...f.document.querySelectorAll("#organize-menu [role='menuitem']")].find((b) => b.textContent === "Pin to Favorites");
  assert.ok(pinAlpha, "Pin to Favorites appears in remote folder sidebar menu");
  pinAlpha.click();

  // Pin beta's "On Duty" via keyboard Shift+F10
  const betaFolderBtn = f.document.querySelector('#folders button.folder[data-account-id="beta"][data-folder-id="On Duty"]');
  betaFolderBtn.focus();
  betaFolderBtn.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "F10", shiftKey: true, bubbles: true, cancelable: true }));
  const pinBeta = [...f.document.querySelectorAll("#organize-menu [role='menuitem']")].find((b) => b.textContent === "Pin to Favorites");
  assert.ok(pinBeta, "Pin to Favorites appears on Shift+F10");
  pinBeta.click();

  // Pin Local Folder "Volunteer Notes" via contextmenu
  const localLine = f.document.querySelector('#folders button.folder[data-account-id="__morrow_local__"][data-folder-id="local-custom-1"]').closest(".folder-line");
  localLine.dispatchEvent(new f.window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 20, clientY: 30 }));
  const pinLocal = [...f.document.querySelectorAll("#organize-menu [role='menuitem']")].find((b) => b.textContent === "Pin to Favorites");
  assert.ok(pinLocal, "Pin to Favorites appears in Local Folders sidebar menu");
  pinLocal.click();

  // Virtual folder must NOT open a sidebar menu
  const virtualLine = f.document.querySelector('#folders button.folder[data-account-id="alpha"][data-folder-id="__morrow_unread__"]').closest(".folder-line");
  virtualLine.dispatchEvent(new f.window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 20, clientY: 30 }));
  assert.equal(f.document.getElementById("organize-menu").hidden, true);

  // Zero IPC side effects from pinning
  assert.deepEqual(f.json("ipcCalls"), []);

  // Original folders remain in their account trees
  assert.ok(f.document.querySelector('#folders button.folder[data-account-id="alpha"][data-folder-id="Projects/On Duty"]'));
  assert.ok(f.document.querySelector('#folders button.folder[data-account-id="beta"][data-folder-id="On Duty"]'));
  assert.ok(f.document.querySelector('#folders button.folder[data-account-id="__morrow_local__"][data-folder-id="local-custom-1"]'));

  // Favorites section is above All Account Mail and disambiguates same-named favorites
  const navChildren = [...f.document.getElementById("folders").children];
  const favHeadingIdx = navChildren.findIndex((node) => node.dataset?.testid === "favorites-section");
  const allMailIdx = navChildren.findIndex((node) => node.dataset?.testid === "all-account-mail");
  assert.ok(favHeadingIdx === 0 && favHeadingIdx < allMailIdx, "Favorites sits at the top above All Account Mail");

  const favItems = [...f.document.querySelectorAll('#folders [data-testid="favorite-folder-item"]')];
  assert.equal(favItems.length, 3);
  assert.equal(favItems[0].querySelector(".name").textContent, "On Duty");
  assert.equal(favItems[0].querySelector(".favorite-mailbox").textContent, "payroll@alpha.invalid");
  assert.equal(favItems[1].querySelector(".name").textContent, "On Duty");
  assert.equal(favItems[1].querySelector(".favorite-mailbox").textContent, "shared@beta.invalid");
  assert.equal(favItems[2].querySelector(".name").textContent, "Volunteer Notes");
  assert.equal(favItems[2].querySelector(".favorite-mailbox"), null, "unique name omits redundant mailbox tag");

  // Reorder: move Volunteer Notes up via favorite context menu
  favItems[2].dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "F10", shiftKey: true, bubbles: true, cancelable: true }));
  const moveUp = [...f.document.querySelectorAll("#organize-menu [role='menuitem']")].find((b) => b.textContent === "Move up in Favorites");
  moveUp.click();

  // Verify persisted localStorage only stores stable IDs + order
  const storedRaw = JSON.parse(f.storage.getItem(favs.STORAGE_KEY));
  assert.deepEqual(storedRaw, [
    { accountId: "alpha", folderId: "Projects/On Duty", providerId: "alpha-onduty-id" },
    { accountId: "__morrow_local__", folderId: "local-custom-1" },
    { accountId: "beta", folderId: "On Duty", providerId: "beta-onduty-lbl" },
  ]);

  // Simulate full restart with persisted localStorage
  const restarted = createFixture(t, f.storageSeed());
  const restoredItems = [...restarted.document.querySelectorAll('#folders [data-testid="favorite-folder-item"]')];
  assert.equal(restoredItems.length, 3);
  assert.deepEqual(restoredItems.map((el) => el.dataset.folderId), ["Projects/On Duty", "local-custom-1", "On Duty"]);

  // Keyboard arrow navigation + collapse/expand + activation
  const foldersNav = restarted.document.getElementById("folders");
  const favHeading = restarted.document.querySelector('[data-testid="favorites-section"]');
  favHeading.focus();
  restarted.document.activeElement.dispatchEvent(new restarted.window.KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true, cancelable: true }));
  assert.equal(restarted.document.querySelectorAll('[data-testid="favorite-folder-item"]').length, 0, "ArrowLeft collapses Favorites");
  assert.equal(restarted.storage.getItem(favs.COLLAPSED_KEY), "1");

  restarted.document.querySelector('[data-testid="favorites-section"]').focus();
  restarted.document.activeElement.dispatchEvent(new restarted.window.KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true, cancelable: true }));
  assert.equal(restarted.document.querySelectorAll('[data-testid="favorite-folder-item"]').length, 3, "ArrowRight expands Favorites");

  // ArrowDown moves across all 3 favorite items, then activate each
  restarted.document.querySelector('[data-testid="favorites-section"]').focus();
  for (const expected of [
    { accountId: "alpha", folderId: "Projects/On Duty" },
    { accountId: "__morrow_local__", folderId: "local-custom-1" },
    { accountId: "beta", folderId: "On Duty" },
  ]) {
    restarted.document.activeElement.dispatchEvent(new restarted.window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
    const active = restarted.document.activeElement;
    assert.equal(active.dataset.accountId, expected.accountId);
    assert.equal(active.dataset.folderId, expected.folderId);
    active.click();
    await tick();
    assert.equal(restarted.run("state.accountId"), expected.accountId);
    assert.equal(restarted.run("state.folderId"), expected.folderId);
    const liveFav = restarted.document.querySelector(`#folders [data-testid="favorite-folder-item"][data-account-id="${expected.accountId}"][data-folder-id="${expected.folderId}"]`);
    assert.equal(liveFav.getAttribute("aria-current"), "true");
    assert.equal(restarted.document.activeElement, liveFav);
    assert.equal(
      restarted.document.querySelector(`#folders button.folder[data-account-id="${expected.accountId}"][data-folder-id="${expected.folderId}"]`).getAttribute("aria-current"),
      "true"
    );
  }
});

test("folder rename updates favorite label by stable ID, and deleted folder enters safe unavailable state with one-click unpin and zero sync", async (t) => {
  const seed = {
    [favs.STORAGE_KEY]: JSON.stringify([
      { accountId: "alpha", folderId: "Projects/On Duty", providerId: "alpha-onduty-id" },
      { accountId: "beta", folderId: "On Duty", providerId: "beta-onduty-lbl" },
      { accountId: "__morrow_local__", folderId: "local-custom-1" },
    ]),
  };
  const f = createFixture(t, seed);

  // Rename alpha folder (stable id) and beta folder (stable providerId, updated path id) and local folder (stable id)
  f.run(`
    const alphaTarget = state.accounts[0].folders.more.find((row) => row.id === "Projects/On Duty");
    alphaTarget.name = "Payroll Close";
    const betaTarget = state.accounts[1].folders.more.find((row) => row.id === "On Duty");
    betaTarget.id = "On Duty 2026";
    betaTarget.name = "On Duty 2026";
    const localTarget = state.localAccount.folders.primary.find((row) => row.id === "local-custom-1");
    localTarget.name = "Volunteer Archive";
    renderAccounts();
  `);

  const renamedItems = [...f.document.querySelectorAll('#folders [data-testid="favorite-folder-item"]')];
  assert.deepEqual(renamedItems.map((el) => el.querySelector(".name").textContent), [
    "Payroll Close",
    "On Duty 2026",
    "Volunteer Archive",
  ]);
  // Folder filter finds renamed favorite even when collapsed
  f.run('writeFavoriteFoldersCollapsed(true); renderAccounts();');
  assert.equal(f.document.querySelectorAll('#folders [data-testid="favorite-folder-item"]').length, 0);
  const filter = f.document.getElementById("folder-filter");
  filter.value = "Payroll";
  filter.dispatchEvent(new f.window.Event("input", { bubbles: true }));
  const filteredItems = [...f.document.querySelectorAll('#folders [data-testid="favorite-folder-item"]')];
  assert.equal(filteredItems.length, 1);
  assert.equal(filteredItems[0].querySelector(".name").textContent, "Payroll Close");
  filter.value = "";
  filter.dispatchEvent(new f.window.Event("input", { bubbles: true }));
  f.run('writeFavoriteFoldersCollapsed(false); renderAccounts();');

  // Remove alpha's folder and remove beta account entirely -> safe unavailable handling
  f.run(`
    ipcCalls.length = 0;
    state.accounts[0].folders.more = state.accounts[0].folders.more.filter((row) => row.id !== "Projects/On Duty");
    state.accounts = [state.accounts[0]];
    renderAccounts();
  `);

  const afterRemove = [...f.document.querySelectorAll('#folders [data-testid="favorite-folder-item"]')];
  assert.equal(afterRemove.length, 3);
  assert.equal(afterRemove[0].classList.contains("is-unavailable"), true);
  assert.equal(afterRemove[0].getAttribute("aria-disabled"), "true");
  assert.equal(afterRemove[0].querySelector(".name").textContent, "Unavailable folder");
  assert.equal(afterRemove[0].querySelector(".favorite-mailbox").textContent, "payroll@alpha.invalid");
  assert.equal(afterRemove[1].classList.contains("is-unavailable"), true);
  assert.equal(afterRemove[1].querySelector(".favorite-mailbox").textContent, "Unavailable mailbox");

  // Clicking unavailable favorite does NOT trigger any IPC/sync
  afterRemove[0].click();
  await tick();
  assert.deepEqual(f.json("ipcCalls"), []);
  assert.match(f.document.getElementById("status").textContent, /unavailable/i);

  // One-click unpin removes unavailable favorite cleanly with zero IPC
  const unpinButtons = [...f.document.querySelectorAll('#folders [data-testid="favorite-unpin"]')];
  unpinButtons[0].click();
  unpinButtons[1].click();
  assert.deepEqual(f.json("ipcCalls"), []);
  const remaining = [...f.document.querySelectorAll('#folders [data-testid="favorite-folder-item"]')];
  assert.equal(remaining.length, 1);
  assert.equal(remaining[0].dataset.folderId, "local-custom-1");
});

test("favorite unread count and aria-label stay live when sidebarAccountTreeCache hits", (t) => {
  const seed = {
    [favs.STORAGE_KEY]: JSON.stringify([
      { accountId: "alpha", folderId: "Projects/On Duty", providerId: "alpha-onduty-id" },
    ]),
  };
  const f = createFixture(t, seed);
  const selector = '#folders [data-testid="favorite-folder-item"][data-account-id="alpha"][data-folder-id="Projects/On Duty"]';
  const initialBtn = f.document.querySelector(selector);
  assert.equal(initialBtn.querySelector(".count").textContent, "4");
  assert.equal(initialBtn.querySelector(".count").hidden, false);
  assert.equal(initialBtn.getAttribute("aria-label"), "On Duty, payroll@alpha.invalid, 4 unread. Favorite");

  f.run(`{
    globalThis.__cachedTreeBefore = sidebarAccountTreeCache.get("alpha").tree;
    const target = state.accounts[0].folders.more.find((row) => row.id === "Projects/On Duty");
    target.unreadCount = 12;
    renderAccounts();
  }`);
  assert.equal(f.run('sidebarAccountTreeCache.get("alpha").tree === globalThis.__cachedTreeBefore'), true);
  const fastBtn = f.document.querySelector(selector);
  assert.equal(fastBtn.querySelector(".count").textContent, "12");
  assert.equal(fastBtn.querySelector(".count").hidden, false);
  assert.equal(fastBtn.getAttribute("aria-label"), "On Duty, payroll@alpha.invalid, 12 unread. Favorite");

  // Also verify clearing unreadCount to 0 and full re-render under the same cached tree
  f.run(`{
    const target = state.accounts[0].folders.more.find((row) => row.id === "Projects/On Duty");
    target.unreadCount = 0;
    renderAccounts();
  }`);
  assert.equal(f.run('sidebarAccountTreeCache.get("alpha").tree === globalThis.__cachedTreeBefore'), true);
  assert.equal(fastBtn.querySelector(".count").textContent, "");
  assert.equal(fastBtn.querySelector(".count").hidden, true);
  assert.equal(fastBtn.getAttribute("aria-label"), "On Duty, payroll@alpha.invalid. Favorite");

  f.run(`{
    const target = state.accounts[0].folders.more.find((row) => row.id === "Projects/On Duty");
    target.unreadCount = 7;
    state.folderId = "Projects/Monthly Records";
    renderAccounts();
  }`);
  assert.equal(f.run('sidebarAccountTreeCache.get("alpha").tree === globalThis.__cachedTreeBefore'), true);
  const rerenderedBtn = f.document.querySelector(selector);
  assert.equal(rerenderedBtn.querySelector(".count").textContent, "7");
  assert.equal(rerenderedBtn.querySelector(".count").hidden, false);
  assert.equal(rerenderedBtn.getAttribute("aria-label"), "On Duty, payroll@alpha.invalid, 7 unread. Favorite");
});
