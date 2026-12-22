"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.join(__dirname, "..");
const appSource = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8").replace(/\r\n/g, "\n");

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
    if (ch === "'") { inSingle = true; continue; }
    if (ch === '"') { inDouble = true; continue; }
    if (ch === "`") { inTemplate = true; continue; }
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) return source.slice(start, i + 1);
    }
  }
  throw new Error(`unterminated function ${name}`);
}

class FakeElement {
  constructor(tagName, ownerDocument, id = "") {
    this.tagName = String(tagName).toUpperCase();
    this.ownerDocument = ownerDocument;
    this.id = id;
    this.className = "";
    this.dataset = {};
    this.style = {};
    this.attributes = new Map();
    this.children = [];
    this.childNodes = [];
    this.parentNode = null;
    this.hidden = false;
    this.disabled = false;
    this.inert = false;
    this.open = false;
    this.value = "";
    this.type = "";
    this._textContent = "";
    this._listeners = new Map();
    this._connected = false;
    this.focusCalls = [];
    if (id) ownerDocument._byId.set(id, this);
  }

  get isConnected() {
    if (this === this.ownerDocument.body || this === this.ownerDocument.documentElement) return true;
    let cur = this.parentNode;
    while (cur) {
      if (cur === this.ownerDocument.body || cur === this.ownerDocument.documentElement) return true;
      cur = cur.parentNode;
    }
    return this._connected;
  }

  get textContent() {
    if (!this.childNodes.length) return this._textContent;
    return this.childNodes.map((node) => (typeof node === "string" ? node : node.textContent)).join("");
  }

  set textContent(value) {
    this.children = [];
    this.childNodes = [];
    this._textContent = String(value ?? "");
  }

  set innerHTML(_value) {
    throw new Error("innerHTML is forbidden in W1-UI-C empty-state DOM");
  }

  setAttribute(name, value) {
    if (name === "style") throw new Error("inline style attribute is forbidden under style-src 'self'");
    this.attributes.set(name, String(value));
  }

  getAttribute(name) {
    return this.attributes.has(name) ? this.attributes.get(name) : null;
  }

  appendChild(node) {
    if (typeof node === "string") {
      this.childNodes.push(node);
      return node;
    }
    if (node.parentNode) node.remove();
    node.parentNode = this;
    this.children.push(node);
    this.childNodes.push(node);
    return node;
  }

  append(...nodes) {
    for (const node of nodes) this.appendChild(node);
  }

  remove() {
    if (!this.parentNode) return;
    this.parentNode.children = this.parentNode.children.filter((child) => child !== this);
    this.parentNode.childNodes = this.parentNode.childNodes.filter((child) => child !== this);
    this.parentNode = null;
  }

  contains(target) {
    let cur = target;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parentNode;
    }
    return false;
  }

  closest(selector) {
    const wantsHidden = selector.includes("[hidden]");
    const wantsInert = selector.includes("[inert]");
    let cur = this;
    while (cur) {
      if (wantsHidden && cur.hidden) return cur;
      if (wantsInert && cur.inert) return cur;
      cur = cur.parentNode;
    }
    return null;
  }

  focus(options) {
    this.focusCalls.push(options || null);
    this.ownerDocument.activeElement = this;
  }

  addEventListener(type, fn, capture = false) {
    const key = `${type}:${capture ? "1" : "0"}`;
    const list = this._listeners.get(key) || [];
    list.push(fn);
    this._listeners.set(key, list);
  }

  dispatchEvent(event) {
    event.target = this;
    if (this.ownerDocument) {
      const cap = this.ownerDocument._listeners.get(`${event.type}:1`) || [];
      for (const fn of [...cap]) fn(event);
    }
    const targetListeners = [
      ...(this._listeners.get(`${event.type}:1`) || []),
      ...(this._listeners.get(`${event.type}:0`) || []),
    ];
    for (const fn of targetListeners) fn(event);
    if (event.bubbles && this.ownerDocument) {
      const bub = this.ownerDocument._listeners.get(`${event.type}:0`) || [];
      for (const fn of [...bub]) fn(event);
    }
    return !event.defaultPrevented;
  }

  click() {
    this.dispatchEvent({ type: "click", bubbles: true, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } });
  }

  querySelectorAll(selector) {
    const results = [];
    const match = (el) => {
      if (selector === "button") return el.tagName === "BUTTON";
      if (selector === ".empty") return el.className.split(/\s+/).includes("empty");
      if (selector === "p") return el.tagName === "P";
      return false;
    };
    const walk = (node) => {
      for (const child of node.children) {
        if (match(child)) results.push(child);
        walk(child);
      }
    };
    walk(this);
    return results;
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }
}

class FakeDialogElement extends FakeElement {
  constructor(ownerDocument, id = "") {
    super("dialog", ownerDocument, id);
  }
}

FakeDialogElement.prototype.showModal = function showModal() {
  if (this.open) throw new Error("InvalidStateError");
  this.open = true;
  const firstFocusable = this.querySelector("button");
  if (firstFocusable) firstFocusable.focus();
  else this.ownerDocument.activeElement = this;
};

FakeDialogElement.prototype.close = function close() {
  if (!this.open) return;
  this.open = false;
  if (this.contains(this.ownerDocument.activeElement)) {
    this.ownerDocument.activeElement = this.ownerDocument.body;
  }
  this.dispatchEvent({ type: "close", bubbles: false, defaultPrevented: false });
};

function createFakeDocument() {
  const doc = {
    _byId: new Map(),
    _listeners: new Map(),
    activeElement: null,
    createElement(tag) {
      if (String(tag).toLowerCase() === "dialog") return new FakeDialogElement(doc);
      return new FakeElement(tag, doc);
    },
    createTextNode(text) {
      return String(text);
    },
    getElementById(id) {
      return doc._byId.get(id) || null;
    },
    addEventListener(type, fn, capture = false) {
      const key = `${type}:${capture ? "1" : "0"}`;
      const list = doc._listeners.get(key) || [];
      list.push(fn);
      doc._listeners.set(key, list);
    },
  };
  doc.documentElement = new FakeElement("html", doc);
  doc.body = new FakeElement("body", doc);
  doc.documentElement.appendChild(doc.body);
  doc.activeElement = doc.body;
  return doc;
}

function testDialogFocusRestoration() {
  const doc = createFakeDocument();
  const win = { document: doc, HTMLDialogElement: FakeDialogElement };
  const snippet = [
    "const dialogCloseGen = new WeakMap();",
    "const dialogClosePromise = new WeakMap();",
    "const dialogReturnFocus = new WeakMap();",
    extractFunction(appSource, "canRestoreDialogFocus"),
    extractFunction(appSource, "rememberDialogReturnFocus"),
    extractFunction(appSource, "restoreDialogReturnFocus"),
    extractFunction(appSource, "installDialogFocusRestore"),
    extractFunction(appSource, "clearDialogMotion"),
    extractFunction(appSource, "openDialog"),
    extractFunction(appSource, "closeDialog"),
    "installDialogFocusRestore(window);",
    "({ openDialog, closeDialog })",
  ].join("\n\n");

  const context = vm.createContext({
    window: win,
    document: doc,
    HTMLDialogElement: FakeDialogElement,
    $: (id) => doc.getElementById(id),
    motionApi: () => null,
    closeOrganizeMenu: () => {},
  });
  const { openDialog, closeDialog } = vm.runInContext(snippet, context);

  // 1. Settings dialog opened via openDialog -> closed via Escape/close restores focus to trigger
  const settingsOpen = new FakeElement("button", doc, "settings-open");
  const settingsDialog = new FakeDialogElement(doc, "settings");
  const settingsCloseBtn = new FakeElement("button", doc, "settings-close");
  settingsDialog.appendChild(settingsCloseBtn);
  doc.body.append(settingsOpen, settingsDialog);

  settingsOpen.focus();
  openDialog("settings");
  assert.equal(settingsDialog.open, true);
  assert.equal(doc.activeElement, settingsCloseBtn);
  settingsDialog.close();
  assert.equal(doc.activeElement, settingsOpen, "closing #settings must restore focus to #settings-open");

  // 2. Direct dialog.showModal() (as used by motion.openModal) also restores focus
  const moveTrigger = new FakeElement("button", doc, "move-btn");
  const movePicker = new FakeDialogElement(doc, "move-picker");
  const moveOk = new FakeElement("button", doc, "move-ok");
  movePicker.appendChild(moveOk);
  doc.body.append(moveTrigger, movePicker);

  moveTrigger.focus();
  movePicker.showModal();
  assert.equal(doc.activeElement, moveOk);
  movePicker.close();
  assert.equal(doc.activeElement, moveTrigger, "closing direct showModal() dialog must restore focus");

  // 3. Nested dialogs restore focus in LIFO order
  const outerTrigger = new FakeElement("button", doc, "label-btn");
  const outerDialog = new FakeDialogElement(doc, "label-picker");
  const innerTrigger = new FakeElement("button", doc, "scheduled-btn");
  const innerDialog = new FakeDialogElement(doc, "scheduled-dialog");
  const innerClose = new FakeElement("button", doc, "scheduled-close");
  outerDialog.appendChild(innerTrigger);
  innerDialog.appendChild(innerClose);
  doc.body.append(outerTrigger, outerDialog, innerDialog);

  outerTrigger.focus();
  openDialog("label-picker");
  innerTrigger.focus();
  openDialog("scheduled-dialog");
  assert.equal(doc.activeElement, innerClose);
  closeDialog("scheduled-dialog");
  assert.equal(doc.activeElement, innerTrigger, "closing nested dialog must return focus to outer dialog trigger");
  closeDialog("label-picker");
  assert.equal(doc.activeElement, outerTrigger, "closing outer dialog must return focus to page trigger");

  // 4. Custom focus target in dialog close listener must NOT be overwritten
  const reader = new FakeElement("section", doc, "reader");
  const saveTrigger = new FakeElement("button", doc, "save-list-open");
  const saveDialog = new FakeDialogElement(doc, "reader-save-list");
  const saveDismiss = new FakeElement("button", doc, "save-dismiss");
  saveDialog.appendChild(saveDismiss);
  doc.body.append(reader, saveTrigger, saveDialog);
  saveDialog.addEventListener("close", () => {
    reader.focus();
  });

  saveTrigger.focus();
  saveDialog.showModal();
  saveDialog.close();
  assert.equal(doc.activeElement, reader, "custom close listener focus target must win over default restoration");

  // 5. Detached or disabled opener must not throw or receive focus
  const ephemeralTrigger = new FakeElement("button", doc, "ephemeral-btn");
  const ephemeralDialog = new FakeDialogElement(doc, "ephemeral-dialog");
  doc.body.append(ephemeralTrigger, ephemeralDialog);
  ephemeralTrigger.focus();
  openDialog("ephemeral-dialog");
  ephemeralTrigger.remove();
  ephemeralDialog.close();
  assert.equal(doc.activeElement, doc.body, "detached opener must be skipped safely");
}

function testMailListEmptyStateActions() {
  const doc = createFakeDocument();
  const searchInput = new FakeElement("input", doc, "search-query");
  const filterInput = new FakeElement("input", doc, "list-filter");
  const recipientAddressInput = new FakeElement("input", doc, "recipient-filter-address");
  const recipientErrorEl = new FakeElement("p", doc, "recipient-filter-error");
  doc.body.append(searchInput, filterInput, recipientAddressInput, recipientErrorEl);

  const calls = [];
  const state = {
    accounts: [],
    emails: [],
    query: "",
    outbox: false,
    outboxError: "",
    listLoading: false,
    listSearchError: "",
    listFilterError: false,
    hasFilesOnly: false,
    toMeOnly: false,
    recipientFilter: null,
    senderFilter: "",
    allInbox: false,
    allInboxUnreadOnly: false,
    allInboxStarredOnly: false,
    allInboxFolder: "inbox",
    selectedIds: [],
    selectionAnchor: "",
    listOffset: 0,
    listCursors: [],
  };

  let currentAccount = null;
  let currentFolder = null;
  let folderSync = null;

  const snippet = [
    extractFunction(appSource, "createMailListEmptyState"),
    extractFunction(appSource, "clearMailListSearch"),
    extractFunction(appSource, "clearMailListFilters"),
    extractFunction(appSource, "buildMailListEmptyState"),
    "({ createMailListEmptyState, clearMailListSearch, clearMailListFilters, buildMailListEmptyState })",
  ].join("\n\n");

  const context = vm.createContext({
    document: doc,
    state,
    $: (id) => doc.getElementById(id),
    guard: (fn) => fn(),
    redactDebugText: (v) => String(v),
    selectedAccount: () => currentAccount,
    currentListFilter: () => filterInput.value.trim(),
    currentFolderSync: () => folderSync,
    activeRecipientFilter: () => state.recipientFilter,
    activeSenderFilter: () => state.senderFilter,
    outboxEmptyCopy: () => "No scheduled or waiting messages.",
    allAccountMailEmptyCopy: (u, s) => (u ? "No unread mail." : s ? "No starred mail." : "No mail."),
    openConnectFor: (arg) => calls.push(["openConnectFor", arg]),
    applySearch: () => { calls.push(["applySearch", searchInput.value]); },
    clearSearchDateRange: () => { calls.push(["clearSearchDateRange"]); },
    clearListFilterInput: () => { filterInput.value = ""; calls.push(["clearListFilterInput"]); },
    loadList: (...args) => { calls.push(["loadList", ...args]); },
    loadScheduled: () => { calls.push(["loadScheduled"]); },
    refresh: () => { calls.push(["refresh"]); },
    selectAggregateMail: (view) => { calls.push(["selectAggregateMail", view]); },
    renderList: () => { calls.push(["renderList"]); },
  });

  const { clearMailListFilters, buildMailListEmptyState } = vm.runInContext(snippet, context);

  // Case 1: No accounts -> Connect mailbox
  let el = buildMailListEmptyState({ listQuery: "", folder: null, account: null });
  assert.match(el.textContent, /Connect a mailbox/);
  let buttons = el.querySelectorAll("button");
  assert.equal(buttons.length, 1);
  assert.equal(buttons[0].textContent, "Connect mailbox");
  buttons[0].click();
  assert.deepEqual(calls.pop(), ["openConnectFor", null]);

  // Case 2: Search loading -> plain <p class="empty"> with exact text and 0 buttons
  state.accounts = [{ id: "acc-1" }];
  currentAccount = state.accounts[0];
  state.query = "invoice";
  searchInput.value = "invoice";
  state.listLoading = true;
  el = buildMailListEmptyState({ listQuery: "", folder: null, account: currentAccount });
  assert.equal(el.tagName, "P");
  assert.equal(el.textContent, "Searching downloaded mail…");
  assert.equal(el.querySelectorAll("button").length, 0);

  // Case 3: Search error -> Retry + Clear search
  state.listLoading = false;
  state.listSearchError = "Index unavailable";
  el = buildMailListEmptyState({ listQuery: "", folder: null, account: currentAccount });
  assert.match(el.textContent, /Could not search downloaded mail\..*Index unavailable/);
  buttons = el.querySelectorAll("button");
  assert.deepEqual(buttons.map((b) => b.textContent), ["Retry", "Clear search"]);
  buttons[0].click();
  assert.deepEqual(calls.pop(), ["applySearch", "invoice"]);
  buttons[1].click();
  assert.equal(searchInput.value, "");
  assert.deepEqual(calls.pop(), ["applySearch", ""]);
  assert.deepEqual(calls.pop(), ["clearSearchDateRange"]);

  // Case 4: Search zero results -> Clear search
  state.listSearchError = "";
  searchInput.value = "missing";
  state.query = "missing";
  el = buildMailListEmptyState({ listQuery: "", folder: null, account: currentAccount });
  assert.match(el.textContent, /No downloaded messages match/);
  buttons = el.querySelectorAll("button");
  assert.deepEqual(buttons.map((b) => b.textContent), ["Clear search"]);
  buttons[0].click();
  assert.equal(searchInput.value, "");
  assert.deepEqual(calls.pop(), ["applySearch", ""]);
  calls.length = 0;

  // Case 5: Filter error + Clear filter
  state.query = "";
  filterInput.value = "receipt";
  state.listFilterError = true;
  el = buildMailListEmptyState({ listQuery: "receipt", folder: null, account: currentAccount });
  assert.match(el.textContent, /Could not filter downloaded mail/);
  buttons = el.querySelectorAll("button");
  assert.deepEqual(buttons.map((b) => b.textContent), ["Retry", "Clear filter"]);
  buttons[0].click();
  assert.deepEqual(calls.pop(), ["loadList", false, 0]);
  buttons[1].click();
  assert.equal(filterInput.value, "");
  assert.equal(state.listFilterError, false);
  assert.deepEqual(calls.pop(), ["loadList", false, 0]);
  calls.length = 0;

  // Case 6: Outbox error -> no duplicate Retry button in .empty (renderList renders p.outbox-load-error with Retry)
  state.outbox = true;
  state.outboxError = "DB busy";
  el = buildMailListEmptyState({ listQuery: "", folder: null, account: currentAccount });
  assert.match(el.textContent, /Waiting sends are unknown/);
  assert.equal(el.tagName, "P");
  assert.equal(el.querySelectorAll("button").length, 0, "outbox error empty state must not duplicate Retry button");
  state.outbox = false;
  state.outboxError = "";

  // Case 7: Unsynced live folder -> Sync
  currentFolder = { id: "INBOX", syncs: true };
  folderSync = null;
  el = buildMailListEmptyState({ listQuery: "", folder: currentFolder, account: currentAccount });
  assert.match(el.textContent, /Mail has not been downloaded/);
  buttons = el.querySelectorAll("button");
  assert.deepEqual(buttons.map((b) => b.textContent), ["Sync"]);
  buttons[0].click();
  assert.deepEqual(calls.pop(), ["refresh"]);
  calls.length = 0;

  // Case 8: Backend filters (toMeOnly, recipientFilter, senderFilter) with 0 results -> Clear filter (even under allInbox / local)
  state.emails = [];
  state.allInbox = true;
  state.toMeOnly = true;
  el = buildMailListEmptyState({ listQuery: "", folder: currentFolder, account: currentAccount });
  buttons = el.querySelectorAll("button");
  assert.deepEqual(buttons.map((b) => b.textContent), ["Clear filter"], "toMeOnly 0 results under allInbox must show Clear filter");
  state.toMeOnly = false;
  state.allInbox = false;

  state.recipientFilter = { address: "alice@example.com", field: "either" };
  recipientAddressInput.value = "alice@example.com";
  recipientErrorEl.textContent = "Enter one full email address.";
  el = buildMailListEmptyState({ listQuery: "", folder: currentFolder, account: { id: "local", isLocal: true } });
  buttons = el.querySelectorAll("button");
  assert.deepEqual(buttons.map((b) => b.textContent), ["Clear filter"], "recipientFilter 0 results must show Clear filter");
  buttons[0].click();
  assert.equal(state.recipientFilter, null);
  assert.equal(recipientAddressInput.value, "", "#recipient-filter-address must be cleared");
  assert.equal(recipientErrorEl.textContent, "", "#recipient-filter-error must be cleared");
  assert.deepEqual(calls.pop(), ["loadList", false, 0]);
  calls.length = 0;

  state.senderFilter = "bob@example.com";
  el = buildMailListEmptyState({ listQuery: "", folder: currentFolder, account: currentAccount });
  buttons = el.querySelectorAll("button");
  assert.deepEqual(buttons.map((b) => b.textContent), ["Clear filter"], "senderFilter 0 results must show Clear filter");
  buttons[0].click();
  assert.equal(state.senderFilter, "");
  assert.deepEqual(calls.pop(), ["loadList", false, 0]);
  calls.length = 0;

  // Case 9: Search mode with toMeOnly active -> clearMailListFilters must reload via loadList(false, 0)
  state.query = "invoice";
  state.toMeOnly = true;
  clearMailListFilters();
  assert.equal(state.toMeOnly, false);
  assert.deepEqual(calls.pop(), ["loadList", false, 0], "clearing toMeOnly during search must call loadList(false, 0)");
  calls.length = 0;

  // Case 10: Search mode without toMeOnly -> clearMailListFilters only re-renders client list
  state.query = "invoice";
  state.toMeOnly = false;
  clearMailListFilters();
  assert.deepEqual(calls.pop(), ["renderList"], "clearing client-only filters during search without toMeOnly should call renderList");
  state.query = "";
}

testDialogFocusRestoration();
testMailListEmptyStateActions();
console.log("PASS check-uiux-w1-dialog-empty");
