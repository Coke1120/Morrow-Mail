#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");
const appSource = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8").replace(/\r\n/g, "\n");
const appCss = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8").replace(/\r\n/g, "\n");
const indexHtml = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8").replace(/\r\n/g, "\n");
const { readExpectedFeatures } = require("./check-boot-path/feature-catalog");

function extractFunction(source, name) {
  const match = new RegExp(`(?:async\\s+)?function\\s+${name}\\s*\\(`).exec(source);
  assert.ok(match, `expected function ${name} in renderer/app.js`);
  const start = match.index;
  let parenDepth = 0;
  let paramsEnd = -1;
  for (let i = source.indexOf("(", start); i < source.length; i += 1) {
    if (source[i] === "(") parenDepth += 1;
    else if (source[i] === ")") {
      parenDepth -= 1;
      if (parenDepth === 0) {
        paramsEnd = i;
        break;
      }
    }
  }
  assert.ok(paramsEnd > start, `expected parameter list end for ${name}`);
  const openBrace = source.indexOf("{", paramsEnd);
  assert.ok(openBrace > paramsEnd, `expected body for ${name}`);
  let depth = 0;
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let inLineComment = false;
  let inBlockComment = false;
  let escaped = false;
  for (let i = openBrace; i < source.length; i += 1) {
    const ch = source[i];
    const next = source[i + 1];
    if (inLineComment) {
      if (ch === "\n") inLineComment = false;
      continue;
    }
    if (inBlockComment) {
      if (ch === "*" && next === "/") {
        inBlockComment = false;
        i += 1;
      }
      continue;
    }
    if (inSingle || inDouble || inTemplate) {
      if (escaped) {
        escaped = false;
        continue;
      }
      if (ch === "\\") {
        escaped = true;
        continue;
      }
      if (inSingle && ch === "'") inSingle = false;
      else if (inDouble && ch === '"') inDouble = false;
      else if (inTemplate && ch === "`") inTemplate = false;
      continue;
    }
    if (ch === "/" && next === "/") {
      inLineComment = true;
      i += 1;
      continue;
    }
    if (ch === "/" && next === "*") {
      inBlockComment = true;
      i += 1;
      continue;
    }
    if (ch === "'") {
      inSingle = true;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      continue;
    }
    if (ch === "`") {
      inTemplate = true;
      continue;
    }
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) return source.slice(start, i + 1);
    }
  }
  throw new Error(`unterminated function ${name}`);
}

function makeStorage(seed = {}) {
  const map = new Map(Object.entries(seed));
  return {
    getItem(key) {
      return map.has(key) ? map.get(key) : null;
    },
    setItem(key, value) {
      map.set(key, String(value));
    },
    removeItem(key) {
      map.delete(key);
    },
    dump() {
      return Object.fromEntries(map.entries());
    },
  };
}

function makeElement(id) {
  const attrs = new Map();
  const listeners = new Map();
  const classes = new Set();
  return {
    id,
    hidden: false,
    disabled: false,
    textContent: "",
    title: "",
    scrollTop: 0,
    dataset: {},
    classList: {
      add: (...names) => names.forEach((n) => classes.add(n)),
      remove: (...names) => names.forEach((n) => classes.delete(n)),
      toggle: (n, force) => (force === undefined ? (classes.has(n) ? classes.delete(n) : classes.add(n)) : (force ? classes.add(n) : classes.delete(n))),
      contains: (n) => classes.has(n),
    },
    setAttribute(k, v) {
      attrs.set(k, String(v));
    },
    getAttribute(k) {
      return attrs.has(k) ? attrs.get(k) : null;
    },
    removeAttribute(k) {
      attrs.delete(k);
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    click() {
      for (const fn of listeners.get("click") || []) fn({ preventDefault() {}, stopPropagation() {} });
    },
  };
}

const REQUIRED_FNS = [
  "cleanFolderSortId",
  "normalizeFolderListSorts",
  "readFolderListSorts",
  "writeFolderListSorts",
  "sameFolderSortTarget",
  "findFolderListSortOverride",
  "activeRealFolderSortTarget",
  "mailListSortSummary",
  "paintFolderSortControls",
  "syncMailListSortForCurrentView",
  "rememberCurrentFolderSort",
  "clearCurrentFolderSort",
  "readMailListSort",
  "changeMailListSort",
  "restoreReaderHistoryFilters",
];

function createHarness(storageSeed = {}, accounts = []) {
  const storage = makeStorage(storageSeed);
  const elements = new Map([
    ["mail-view-folder-sort-separator", makeElement("mail-view-folder-sort-separator")],
    ["mail-view-remember-folder-sort", makeElement("mail-view-remember-folder-sort")],
    ["mail-view-clear-folder-sort", makeElement("mail-view-clear-folder-sort")],
    ["folder-sort-indicator", makeElement("folder-sort-indicator")],
    ["message-list", makeElement("message-list")],
    ["list-filter", makeElement("list-filter")],
  ]);
  const loadCalls = [];
  const statuses = [];
  const mailColumnLabels = {
    star: "Star",
    date: "Date",
    sender: "Sender",
    recipient: "Recipient",
    subject: "Subject",
    location: "Location",
  };

  const sandbox = {
    localStorage: storage,
    mailColumnLabels,
    $: (id) => elements.get(id) || null,
    state: {
      accounts,
      accountId: accounts[0]?.id || null,
      folderId: accounts[0]?.folders?.primary?.[0]?.id || null,
      outbox: false,
      allInbox: false,
      query: "",
      listSort: { sortBy: "date", sortDirection: "desc" },
      listCursors: ["cursor-1"],
    },
    generalListSortBeforeChange: null,
    activeFolderSortOverride: false,
    generalListSort: null,
    normalizeAttachmentKind(value) {
      return typeof value === "string" ? value : "";
    },
    selectedAccount() {
      return sandbox.state.accounts.find((a) => a.id === sandbox.state.accountId) || null;
    },
    foldersOf(account) {
      if (!account || !account.folders) return [];
      return [...(account.folders.primary || []), ...(account.folders.more || [])];
    },
    selectedFolderNode() {
      return sandbox.foldersOf(sandbox.selectedAccount()).find((f) => f && f.id === sandbox.state.folderId) || null;
    },
    isVirtualMailbox(folder) {
      return !!(folder && typeof folder === "object" && folder.type === "virtual");
    },
    showStatus(msg) {
      statuses.push(String(msg || ""));
    },
    async loadList(fromNetwork, offset) {
      loadCalls.push({
        fromNetwork,
        offset,
        accountId: sandbox.state.accountId,
        folderId: sandbox.state.folderId,
        outbox: sandbox.state.outbox,
        allInbox: sandbox.state.allInbox,
        query: sandbox.state.query,
        listSort: { ...sandbox.state.listSort },
      });
    },
  };

  const code = REQUIRED_FNS.map((name) => extractFunction(appSource, name)).join("\n\n");
  vm.createContext(sandbox);
  vm.runInContext(code, sandbox);
  sandbox.state.listSort = sandbox.readMailListSort();
  return { sandbox, storage, elements, loadCalls, statuses };
}

function plain(value) {
  return JSON.parse(JSON.stringify(value));
}

function makeFixtureAccounts() {
  return [
    {
      id: "acct-helpdesk",
      email: "helpdesk@example.com",
      folders: {
        primary: [
          { id: "INBOX", name: "Inbox", providerId: "prov-hd-inbox" },
          { id: "Resolved", name: "Resolved", providerId: "prov-hd-resolved" },
        ],
        more: [
          { id: "__morrow_snoozed__", name: "Snoozed", type: "virtual" },
        ],
      },
    },
    {
      id: "acct-booking",
      email: "booking@example.com",
      folders: {
        primary: [
          { id: "INBOX", name: "Inbox", providerId: "prov-bk-inbox" },
          { id: "Resolved", name: "Resolved", providerId: "prov-bk-resolved" },
        ],
        more: [],
      },
    },
  ];
}

function sortMessages(rows, sort) {
  const dir = sort.sortDirection === "asc" ? 1 : -1;
  return rows.slice().sort((a, b) => {
    let cmp = 0;
    if (sort.sortBy === "date") cmp = a.ts - b.ts;
    else if (sort.sortBy === "subject") cmp = a.subject.localeCompare(b.subject);
    else if (sort.sortBy === "sender") cmp = a.sender.localeCompare(b.sender);
    else if (sort.sortBy === "recipient") cmp = a.recipient.localeCompare(b.recipient);
    if (cmp !== 0) return cmp * dir;
    return a.id.localeCompare(b.id) * dir;
  });
}

let passed = 0;
async function check(name, fn) {
  await fn();
  passed += 1;
  console.log(`PASS: ${name}`);
}

(async () => {
  await check("Feature catalog includes folder-sort-override in both renderer/features and boot-path tuple", () => {
    const rendererPath = path.join(root, "renderer/features/900-folder-sort-override.json");
    const bootPath = path.join(root, "scripts/check-boot-path/features/900-folder-sort-override.json");
    assert.ok(fs.existsSync(rendererPath), "missing renderer/features/900-folder-sort-override.json");
    assert.ok(fs.existsSync(bootPath), "missing scripts/check-boot-path/features/900-folder-sort-override.json");
    const rendererObj = JSON.parse(fs.readFileSync(rendererPath, "utf8"));
    const bootTuple = JSON.parse(fs.readFileSync(bootPath, "utf8"));
    assert.equal(rendererObj.id, "folder-sort-override");
    assert.ok(Array.isArray(bootTuple) && bootTuple.length === 4, "boot-path feature must be 4-string tuple");
    assert.deepEqual(bootTuple, [rendererObj.id, rendererObj.title, rendererObj.category, rendererObj.blurb]);
    const expected = readExpectedFeatures();
    assert.ok(expected.some((item) => Array.isArray(item) && item[0] === "folder-sort-override"), "feature catalog should load folder-sort-override");
  });

  await check("HTML and CSS expose accessible folder-sort controls without inline styles or innerHTML", () => {
    assert.match(indexHtml, /id="mail-view-remember-folder-sort"[^>]*data-mail-folder-sort="remember"/);
    assert.match(indexHtml, /id="mail-view-clear-folder-sort"[^>]*data-mail-folder-sort="clear"/);
    assert.match(indexHtml, /id="folder-sort-indicator"/);
    assert.doesNotMatch(indexHtml, /id="mail-view-remember-folder-sort"[^>]*style=/);
    assert.doesNotMatch(indexHtml, /id="mail-view-clear-folder-sort"[^>]*style=/);
    assert.doesNotMatch(indexHtml, /id="folder-sort-indicator"[^>]*style=/);
    assert.match(appCss, /\.folder-sort-indicator\b/);
    for (const fnName of REQUIRED_FNS) {
      const src = extractFunction(appSource, fnName);
      assert.doesNotMatch(src, /innerHTML/, `${fnName} must not use innerHTML`);
    }
  });

  await check("Storage normalization keeps only sort keys and stable folder identity", () => {
    const { sandbox } = createHarness({}, makeFixtureAccounts());
    const normalized = sandbox.normalizeFolderListSorts([
      {
        accountId: "acct-helpdesk",
        folderId: "Resolved",
        providerId: "prov-hd-resolved",
        sortBy: "subject",
        sortDirection: "asc",
        folderName: "SECRET NAME SHOULD BE STRIPPED",
        email: "secret@example.com",
      },
      { accountId: "__proto__", folderId: "INBOX", sortBy: "date", sortDirection: "asc" },
      { accountId: "acct-helpdesk", folderId: "INBOX", sortBy: "invalid", sortDirection: "asc" },
    ]);
    assert.equal(normalized.length, 1);
    assert.deepEqual(Object.keys(normalized[0]).sort(), ["accountId", "folderId", "providerId", "sortBy", "sortDirection"]);
  });

  await check("Two same-name folders under separate accounts keep independent sorts while other folders inherit general sort", async () => {
    const accounts = makeFixtureAccounts();
    const { sandbox, storage, elements } = createHarness({}, accounts);

    // General sort starts as date desc.
    assert.deepEqual(plain(sandbox.readMailListSort()), { sortBy: "date", sortDirection: "desc" });

    // Select acct-helpdesk / Resolved, change to subject asc, remember it.
    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    await sandbox.changeMailListSort("subject");
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });
    assert.equal(sandbox.rememberCurrentFolderSort(), true);

    // General sort must remain date desc!
    assert.deepEqual(plain(sandbox.readMailListSort()), { sortBy: "date", sortDirection: "desc" });
    assert.equal(elements.get("folder-sort-indicator").hidden, false);
    assert.equal(elements.get("mail-view-clear-folder-sort").hidden, false);

    // Select acct-booking / Resolved (same folder name & id, different account!), change to sender asc, remember it.
    sandbox.state.accountId = "acct-booking";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "date", sortDirection: "desc" });
    await sandbox.changeMailListSort("sender");
    assert.equal(sandbox.rememberCurrentFolderSort(), true);
    assert.deepEqual(plain(sandbox.readMailListSort()), { sortBy: "date", sortDirection: "desc" });

    // Switch back and forth between the two same-name folders and an un-overridden Inbox.
    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });

    sandbox.state.accountId = "acct-booking";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "sender", sortDirection: "asc" });

    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "INBOX";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "date", sortDirection: "desc" });
    assert.equal(elements.get("folder-sort-indicator").hidden, true);
    assert.equal(elements.get("mail-view-clear-folder-sort").hidden, true);

    // Verify persisted storage snapshot has both entries and zero folder names.
    const rawSaved = JSON.parse(storage.getItem("morrow.folderListSorts.v1"));
    assert.equal(rawSaved.length, 2);
    assert.equal("name" in rawSaved[0], false);
  });

  await check("Persists across restart, survives stable-ID folder rename, and clears back to general sort", async () => {
    const accounts = makeFixtureAccounts();
    const { sandbox, storage } = createHarness({}, accounts);

    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    await sandbox.changeMailListSort("subject");
    sandbox.rememberCurrentFolderSort();

    sandbox.state.accountId = "acct-booking";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    await sandbox.changeMailListSort("sender");
    sandbox.rememberCurrentFolderSort();

    // Simulate restart with persisted storage AND renamed folder:
    // acct-helpdesk / Resolved renamed in both path id and display name, keeping providerId = "prov-hd-resolved".
    const restartedAccounts = makeFixtureAccounts();
    restartedAccounts[0].folders.primary[1] = {
      id: "Resolved-2026",
      name: "Resolved Incidents",
      providerId: "prov-hd-resolved",
    };
    const restarted = createHarness(storage.dump(), restartedAccounts);

    restarted.sandbox.state.accountId = "acct-helpdesk";
    restarted.sandbox.state.folderId = "Resolved-2026";
    restarted.sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(restarted.sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });

    // Verify stored folderId migrated to new id while keeping providerId.
    const migrated = restarted.sandbox.readFolderListSorts();
    const hdEntry = migrated.find((e) => e.accountId === "acct-helpdesk");
    assert.equal(hdEntry.folderId, "Resolved-2026");
    assert.equal(hdEntry.providerId, "prov-hd-resolved");

    // Clear override on renamed folder -> reverts to general sort (date desc) and reloads page 0.
    const cleared = await restarted.sandbox.clearCurrentFolderSort();
    assert.equal(cleared, true);
    assert.deepEqual(plain(restarted.sandbox.state.listSort), { sortBy: "date", sortDirection: "desc" });
    assert.equal(restarted.loadCalls.length, 1);
    assert.equal(restarted.loadCalls[0].offset, 0);
    assert.deepEqual(plain(restarted.loadCalls[0].listSort), { sortBy: "date", sortDirection: "desc" });

    // Other account's override stays intact.
    restarted.sandbox.state.accountId = "acct-booking";
    restarted.sandbox.state.folderId = "Resolved";
    restarted.sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(restarted.sandbox.state.listSort), { sortBy: "sender", sortDirection: "asc" });
  });

  await check("Special views (Outbox, Search, All Inboxes, virtual folders) are preserved and never overridden", async () => {
    const accounts = makeFixtureAccounts();
    const { sandbox, elements } = createHarness({}, accounts);

    // Save override on acct-helpdesk / Resolved.
    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    await sandbox.changeMailListSort("subject");
    sandbox.rememberCurrentFolderSort();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });

    // Enter Outbox.
    sandbox.state.outbox = true;
    sandbox.syncMailListSortForCurrentView();
    assert.equal(sandbox.activeRealFolderSortTarget(), null);
    assert.equal(elements.get("mail-view-remember-folder-sort").hidden, true);
    assert.equal(elements.get("mail-view-clear-folder-sort").hidden, true);
    assert.equal(elements.get("folder-sort-indicator").hidden, true);
    assert.equal(sandbox.rememberCurrentFolderSort(), false);
    sandbox.state.outbox = false;

    // Enter Search.
    sandbox.state.query = "incident";
    sandbox.syncMailListSortForCurrentView();
    assert.equal(sandbox.activeRealFolderSortTarget(), null);
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "date", sortDirection: "desc" });
    assert.equal(elements.get("mail-view-remember-folder-sort").hidden, true);
    assert.equal(sandbox.rememberCurrentFolderSort(), false);

    // Clear Search -> returns to acct-helpdesk / Resolved override!
    sandbox.state.query = "";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });

    // Enter All Inboxes (aggregate view).
    sandbox.state.allInbox = true;
    sandbox.syncMailListSortForCurrentView();
    assert.equal(sandbox.activeRealFolderSortTarget(), null);
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "date", sortDirection: "desc" });
    assert.equal(elements.get("mail-view-remember-folder-sort").hidden, true);
    sandbox.state.allInbox = false;

    // Enter virtual folder (Snoozed).
    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "__morrow_snoozed__";
    sandbox.syncMailListSortForCurrentView();
    assert.equal(sandbox.activeRealFolderSortTarget(), null);
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "date", sortDirection: "desc" });
    assert.equal(elements.get("mail-view-remember-folder-sort").hidden, true);
    assert.equal(sandbox.rememberCurrentFolderSort(), false);
  });

  await check("Multi-page ordering stays consistent under a remembered folder sort and resets cursors on change", async () => {
    const accounts = makeFixtureAccounts();
    const { sandbox } = createHarness({}, accounts);

    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    await sandbox.changeMailListSort("subject");
    sandbox.rememberCurrentFolderSort();

    // Generate 120 messages spanning 3 pages (page size 50) with interleaved timestamps and subjects.
    const dataset = Array.from({ length: 120 }, (_, i) => ({
      id: `msg-${String(i).padStart(3, "0")}`,
      subject: `Incident-${String(119 - i).padStart(3, "0")}`,
      sender: `user-${String(i % 10).padStart(2, "0")}@example.com`,
      recipient: "helpdesk@example.com",
      ts: 1700000000000 + i * 60000,
    }));

    const ordered = sortMessages(dataset, sandbox.state.listSort);
    const page1 = ordered.slice(0, 50);
    const page2 = ordered.slice(50, 100);
    const page3 = ordered.slice(100, 120);

    assert.equal(page1[0].subject, "Incident-000");
    assert.equal(page1[49].subject, "Incident-049");
    assert.equal(page2[0].subject, "Incident-050");
    assert.equal(page2[49].subject, "Incident-099");
    assert.equal(page3[0].subject, "Incident-100");
    assert.equal(page3[19].subject, "Incident-119");
    assert.ok(page1[49].subject < page2[0].subject, "page 1 -> page 2 boundary must remain sorted");
    assert.ok(page2[49].subject < page3[0].subject, "page 2 -> page 3 boundary must remain sorted");

    // Switching to another folder resets listCursors so pagination starts cleanly.
    sandbox.state.listCursors = ["c1", "c2"];
    sandbox.state.folderId = "INBOX";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listCursors), []);
  });

  await check("Switching between un-overridden views preserves in-memory listSort and restores it after leaving an override", async () => {
    const accounts = makeFixtureAccounts();
    const { sandbox } = createHarness({}, accounts);

    // Mutate in-memory state.listSort without writing to localStorage (as renderer tests do).
    sandbox.state.listSort = { sortBy: "subject", sortDirection: "asc" };
    assert.deepEqual(plain(sandbox.readMailListSort()), { sortBy: "date", sortDirection: "desc" });

    // Switching between two un-overridden views must keep in-memory state.listSort.
    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "INBOX";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });

    sandbox.state.accountId = "acct-booking";
    sandbox.state.folderId = "INBOX";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });

    // Save an override on acct-helpdesk / Resolved (sender asc), then leave it -> must restore general sort.
    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    await sandbox.changeMailListSort("sender");
    sandbox.rememberCurrentFolderSort();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "sender", sortDirection: "asc" });

    // Return to un-overridden INBOX -> restores in-memory general sort (subject asc).
    sandbox.state.folderId = "INBOX";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });

    // Reader history restore into overridden folder syncs activeFolderSortOverride so leaving restores general sort.
    sandbox.state.folderId = "Resolved";
    sandbox.restoreReaderHistoryFilters({
      toMeOnly: false,
      hasFilesOnly: false,
      attachmentKind: "",
      recipientFilter: "",
      listFilter: "",
      listSort: { sortBy: "sender", sortDirection: "asc" },
    });
    assert.equal(sandbox.activeFolderSortOverride, true);
    sandbox.state.folderId = "INBOX";
    sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });
    assert.equal(sandbox.activeFolderSortOverride, false);
  });

  await check("Renaming a folder and recreating a new folder with the old name does not collide across providerIds", async () => {
    const accounts = makeFixtureAccounts();
    const { sandbox, storage } = createHarness({}, accounts);

    // Save sort override on acct-helpdesk / Resolved (providerId = prov-hd-resolved).
    sandbox.state.accountId = "acct-helpdesk";
    sandbox.state.folderId = "Resolved";
    sandbox.syncMailListSortForCurrentView();
    await sandbox.changeMailListSort("subject");
    sandbox.rememberCurrentFolderSort();
    assert.deepEqual(plain(sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });

    // Simulate server rename of prov-hd-resolved -> Resolved-Old AND creation of a new folder named Resolved (prov-hd-resolved-new).
    const renamedAccounts = makeFixtureAccounts();
    renamedAccounts[0].folders.primary = [
      { id: "INBOX", name: "Inbox", providerId: "prov-hd-inbox" },
      { id: "Resolved-Old", name: "Resolved-Old", providerId: "prov-hd-resolved" },
      { id: "Resolved", name: "Resolved", providerId: "prov-hd-resolved-new" },
    ];
    const next = createHarness(storage.dump(), renamedAccounts);

    // Visiting the new Resolved (prov-hd-resolved-new) MUST NOT inherit prov-hd-resolved's sort.
    next.sandbox.state.accountId = "acct-helpdesk";
    next.sandbox.state.folderId = "Resolved";
    next.sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(next.sandbox.state.listSort), { sortBy: "date", sortDirection: "desc" });
    assert.equal(next.elements.get("folder-sort-indicator").hidden, true);

    // Saving and then clearing a sort on the new Resolved (prov-hd-resolved-new) MUST NOT overwrite or clear prov-hd-resolved.
    await next.sandbox.changeMailListSort("recipient");
    next.sandbox.rememberCurrentFolderSort();
    assert.deepEqual(plain(next.sandbox.state.listSort), { sortBy: "recipient", sortDirection: "asc" });
    await next.sandbox.clearCurrentFolderSort();
    assert.deepEqual(plain(next.sandbox.state.listSort), { sortBy: "date", sortDirection: "desc" });

    // Visiting Resolved-Old (prov-hd-resolved) STILL applies its original sort (subject asc) and migrates folderId.
    next.sandbox.state.folderId = "Resolved-Old";
    next.sandbox.syncMailListSortForCurrentView();
    assert.deepEqual(plain(next.sandbox.state.listSort), { sortBy: "subject", sortDirection: "asc" });
    const saved = next.sandbox.readFolderListSorts().find((e) => e.providerId === "prov-hd-resolved");
    assert.equal(saved.folderId, "Resolved-Old");
  });

  console.log(`\nALL ${passed} CHECKS PASSED.`);
})().catch((err) => {
  console.error("FAIL:", err && err.stack ? err.stack : err);
  process.exit(1);
});
