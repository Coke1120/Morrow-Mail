#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");
const appSource = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8").replace(/\r\n/g, "\n");
const appCss = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8").replace(/\r\n/g, "\n");
const folderCollapse = require("../shared/folder-collapse");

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

class FakeClassList {
  constructor(el) {
    this.el = el;
    this._set = new Set();
  }
  _syncFromString(str) {
    this._set = new Set(String(str || "").split(/\s+/).filter(Boolean));
  }
  _toString() {
    return [...this._set].join(" ");
  }
  add(...names) {
    for (const n of names) if (n) this._set.add(n);
    this.el._className = this._toString();
  }
  remove(...names) {
    for (const n of names) this._set.delete(n);
    this.el._className = this._toString();
  }
  toggle(name, force) {
    const on = force === undefined ? !this._set.has(name) : !!force;
    if (on) this._set.add(name);
    else this._set.delete(name);
    this.el._className = this._toString();
    return on;
  }
  contains(name) {
    return this._set.has(name);
  }
  replace(oldName, newName) {
    if (!this._set.has(oldName)) return false;
    this._set.delete(oldName);
    this._set.add(newName);
    this.el._className = this._toString();
    return true;
  }
}

class FakeElement {
  constructor(tagName, ownerDocument, id = "") {
    this.tagName = String(tagName).toUpperCase();
    this.ownerDocument = ownerDocument;
    this._id = "";
    this._className = "";
    this.classList = new FakeClassList(this);
    this.dataset = {};
    this.style = {};
    this.attributes = new Map();
    this.children = [];
    this.childNodes = [];
    this.parentNode = null;
    this.hidden = false;
    this.disabled = false;
    this.tabIndex = 0;
    this.type = "";
    this.value = "";
    this.title = "";
    this._textContent = "";
    this._listeners = new Map();
    if (id) this.id = id;
  }

  get id() {
    return this._id;
  }

  set id(val) {
    if (this._id && this.ownerDocument._byId.get(this._id) === this) {
      this.ownerDocument._byId.delete(this._id);
    }
    this._id = String(val || "");
    if (this._id) this.ownerDocument._byId.set(this._id, this);
  }

  get className() {
    return this._className;
  }

  set className(val) {
    this._className = String(val || "");
    this.classList._syncFromString(this._className);
  }

  get firstElementChild() {
    return this.children[0] || null;
  }

  get lastElementChild() {
    return this.children[this.children.length - 1] || null;
  }

  get isConnected() {
    if (this === this.ownerDocument.body || this === this.ownerDocument.documentElement) return true;
    let cur = this.parentNode;
    while (cur) {
      if (cur === this.ownerDocument.body || cur === this.ownerDocument.documentElement) return true;
      cur = cur.parentNode;
    }
    return false;
  }

  get textContent() {
    if (!this.childNodes.length) return this._textContent;
    return this.childNodes.map((n) => (typeof n === "string" ? n : n.textContent)).join("");
  }

  set textContent(val) {
    this.children = [];
    this.childNodes = [];
    this._textContent = String(val ?? "");
  }

  set innerHTML(_val) {
    throw new Error("innerHTML is forbidden for sidebar unread folders DOM");
  }

  setAttribute(name, value) {
    if (name === "style") throw new Error("inline style attribute is forbidden");
    this.attributes.set(name, String(value));
    if (name === "id") this.id = value;
    if (name === "title") this.title = String(value);
  }

  getAttribute(name) {
    return this.attributes.has(name) ? this.attributes.get(name) : null;
  }

  removeAttribute(name) {
    this.attributes.delete(name);
    if (name === "title") this.title = "";
  }

  appendChild(node) {
    if (node && node._isFragment) {
      for (const child of [...node.children]) this.appendChild(child);
      return node;
    }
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
    for (const n of nodes) this.appendChild(n);
  }

  prepend(...nodes) {
    for (let i = nodes.length - 1; i >= 0; i -= 1) {
      const n = nodes[i];
      if (n.parentNode) n.remove();
      n.parentNode = this;
      this.children.unshift(n);
      this.childNodes.unshift(n);
    }
  }

  insertBefore(node, ref) {
    if (!ref) return this.appendChild(node);
    if (node.parentNode) node.remove();
    const idx = this.children.indexOf(ref);
    if (idx < 0) return this.appendChild(node);
    node.parentNode = this;
    this.children.splice(idx, 0, node);
    const cIdx = this.childNodes.indexOf(ref);
    if (cIdx >= 0) this.childNodes.splice(cIdx, 0, node);
    else this.childNodes.push(node);
    return node;
  }

  replaceChild(nextNode, oldNode) {
    const idx = this.children.indexOf(oldNode);
    if (idx < 0) throw new Error("replaceChild target not found");
    if (nextNode.parentNode) nextNode.remove();
    oldNode.parentNode = null;
    nextNode.parentNode = this;
    this.children[idx] = nextNode;
    const cIdx = this.childNodes.indexOf(oldNode);
    if (cIdx >= 0) this.childNodes[cIdx] = nextNode;
    return oldNode;
  }

  replaceChildren(...nodes) {
    for (const c of this.children) c.parentNode = null;
    this.children = [];
    this.childNodes = [];
    this._textContent = "";
    for (const n of nodes) this.appendChild(n);
  }

  remove() {
    if (!this.parentNode) return;
    const p = this.parentNode;
    p.children = p.children.filter((c) => c !== this);
    p.childNodes = p.childNodes.filter((c) => c !== this);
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

  matches(selector) {
    if (selector === "[data-nav-key]") return this.dataset.navKey !== undefined && this.dataset.navKey !== "";
    if (selector.startsWith("#")) return this.id === selector.slice(1);
    if (selector.startsWith(".")) return this.classList.contains(selector.slice(1));
    if (selector === "button.favorite-folder") return this.tagName === "BUTTON" && this.classList.contains("favorite-folder");
    return false;
  }

  querySelectorAll(selector) {
    const out = [];
    const walk = (el) => {
      for (const child of el.children) {
        if (child.matches(selector)) out.push(child);
        walk(child);
      }
    };
    walk(this);
    return out;
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }

  addEventListener(type, fn) {
    if (!this._listeners.has(type)) this._listeners.set(type, []);
    this._listeners.get(type).push(fn);
  }

  dispatchEvent(event) {
    const ev = Object.assign({
      target: this,
      currentTarget: this,
      defaultPrevented: false,
      preventDefault() { this.defaultPrevented = true; },
      stopPropagation() {},
    }, event);
    const list = this._listeners.get(ev.type) || [];
    for (const fn of list) fn(ev);
    return !ev.defaultPrevented;
  }

  click() {
    this.dispatchEvent({ type: "click" });
  }

  focus() {
    this.ownerDocument.activeElement = this;
  }

  cloneNode() {
    const copy = new FakeElement(this.tagName, this.ownerDocument);
    copy.className = this.className;
    return copy;
  }

  scrollIntoView() {}
}

class FakeDocument {
  constructor() {
    this._byId = new Map();
    this.documentElement = new FakeElement("html", this);
    this.body = new FakeElement("body", this);
    this.documentElement.appendChild(this.body);
    this.activeElement = this.body;
  }
  createElement(tag) {
    return new FakeElement(tag, this);
  }
  createDocumentFragment() {
    const frag = new FakeElement("#fragment", this);
    frag._isFragment = true;
    return frag;
  }
  getElementById(id) {
    const el = this._byId.get(id) || null;
    return el && el.isConnected ? el : null;
  }
}

const failures = [];
function check(name, fn) {
  try {
    fn();
    console.log(`PASS: ${name}`);
  } catch (err) {
    failures.push({ name, message: err.message });
    console.error(`FAIL: ${name} -> ${err.message}`);
  }
}

// 1. Unit checks for sidebarFolderUnreadState, filterUnreadSidebarTree, sidebarRowsFor
check("sidebarFolderUnreadState distinguishes positive, zero, and unknown counts", () => {
  const ctx = {
    isVirtualMailbox: (f) => !!(f && f.type === "virtual"),
    canonicalFolderRole: (v) => String(v || "").toLowerCase(),
  };
  vm.runInNewContext(extractFunction(appSource, "sidebarFolderUnreadState"), ctx);
  const stateOf = (f) => ({ ...ctx.sidebarFolderUnreadState(f) });
  assert.deepStrictEqual(stateOf({ id: "a", unreadCount: 3 }), { state: "unread", count: 3 });
  assert.deepStrictEqual(stateOf({ id: "b", unreadCount: 0 }), { state: "zero", count: 0 });
  assert.deepStrictEqual(stateOf({ id: "c", unreadCount: null }), { state: "unknown", count: null });
  assert.deepStrictEqual(stateOf({ id: "d" }), { state: "unknown", count: null });
  assert.deepStrictEqual(stateOf({ id: "e", unreadCount: "" }), { state: "unknown", count: null });
  assert.deepStrictEqual(stateOf({ id: "f", unreadCount: -1 }), { state: "unknown", count: null });
  assert.deepStrictEqual(stateOf({ id: "g", unreadCount: Number.NaN }), { state: "unknown", count: null });
  assert.deepStrictEqual(stateOf({ id: "h", unreadCount: false }), { state: "unknown", count: null });
});

check("filterUnreadSidebarTree retains unread children under zero-count collapsed parent, active zero-count folder, and unknown count", () => {
  const ctx = {
    isVirtualMailbox: (f) => !!(f && f.type === "virtual"),
    canonicalFolderRole: (v) => String(v || "").toLowerCase(),
    chipLabel: (f) => f.label || f.name || f.id,
  };
  vm.runInNewContext([
    extractFunction(appSource, "sidebarFolderUnreadState"),
    extractFunction(appSource, "filterSidebarTree"),
    extractFunction(appSource, "filterUnreadSidebarTree"),
    extractFunction(appSource, "sidebarRowsFor"),
  ].join("\n"), ctx);

  const tree = [
    { id: "INBOX", name: "Inbox", depth: 0, unreadCount: 0 },
    { id: "Events", name: "Events", depth: 0, unreadCount: 0 },
    { id: "Events/2026", name: "2026", parentId: "Events", depth: 1, unreadCount: 0 },
    { id: "Events/2026/Replies", name: "Replies", parentId: "Events/2026", depth: 2, unreadCount: 4 },
    { id: "EmptyBranch", name: "EmptyBranch", depth: 0, unreadCount: 0 },
    { id: "EmptyBranch/Child", name: "Child", parentId: "EmptyBranch", depth: 1, unreadCount: 0 },
    { id: "Archive", name: "Archive", depth: 0, unreadCount: null },
    { id: "Projects", name: "Projects", depth: 0, unreadCount: 0 },
    { id: "Projects/CurrentZero", name: "CurrentZero", parentId: "Projects", depth: 1, unreadCount: 0 },
  ];

  // Collapse Events so we prove Unread folders mode expands ancestor paths to matching children
  const rows = ctx.sidebarRowsFor(
    tree,
    "acc1",
    { acc1: ["Events", "Projects"] },
    "",
    folderCollapse,
    { unreadOnly: true, selectedAccountId: "acc1", selectedFolderId: "Projects/CurrentZero", allInbox: false, outbox: false }
  );

  assert.deepEqual(Array.from(rows, (r) => r.id), [
    "Events",
    "Events/2026",
    "Events/2026/Replies",
    "Archive",
    "Projects",
    "Projects/CurrentZero",
  ]);
  const byId = new Map(rows.map((r) => [r.id, r]));
  assert.strictEqual(byId.get("Events").hasChild, true);
  assert.strictEqual(byId.get("Events").expanded, true);
  assert.strictEqual(byId.get("Events/2026").hasChild, true);
  assert.strictEqual(byId.get("Events/2026").expanded, true);
  assert.strictEqual(byId.get("Projects").hasChild, true);
  assert.strictEqual(byId.get("Projects").expanded, true);
  assert.strictEqual(byId.has("EmptyBranch"), false);
  assert.strictEqual(byId.has("INBOX"), false);

  // Backward compatibility with 5-arg sidebarRowsFor
  const normalRows = ctx.sidebarRowsFor(tree, "acc1", { acc1: ["Events"] }, "", folderCollapse);
  assert.strictEqual(normalRows.some((r) => r.id === "INBOX"), true);
  assert.strictEqual(normalRows.some((r) => r.id === "Events/2026"), false);
});

// 2. Full DOM + keyboard toggle + local unread count change + focus + Show all folders
check("DOM flow: keyboard toggle, unknown count badge, active 0-unread retention, live unread update, Show all folders & focus", () => {
  const doc = new FakeDocument();
  const sideMail = doc.createElement("div");
  sideMail.id = "side-mail";
  const folderTools = doc.createElement("div");
  folderTools.className = "folder-tools";
  const filterWrap = doc.createElement("div");
  filterWrap.className = "folder-filter";
  const filterInput = doc.createElement("input");
  filterInput.id = "folder-filter";
  filterWrap.appendChild(filterInput);
  const collapseBtn = doc.createElement("button");
  collapseBtn.id = "folder-collapse-all";
  folderTools.append(filterWrap, collapseBtn);
  const nav = doc.createElement("nav");
  nav.id = "folders";
  sideMail.append(folderTools, nav);
  doc.body.appendChild(sideMail);

  let syncCalls = 0;
  let openMessageId = "msg-42";
  const account1 = {
    id: "acc1",
    email: "duty@example.org",
    folders: [
      { id: "INBOX", name: "Inbox", unreadCount: 0 },
      { id: "Ops", name: "Ops", unreadCount: 0 },
      { id: "Ops/Urgent", name: "Urgent", parentId: "Ops", unreadCount: 2 },
      { id: "UnknownBox", name: "UnknownBox", unreadCount: undefined },
      { id: "Quiet", name: "Quiet", unreadCount: 0 },
    ],
  };
  const localAccount = {
    id: "__morrow_local__",
    isLocal: true,
    name: "Local Folders",
    folders: [
      { id: "saved", name: "Saved", type: "local" },
    ],
  };

  const state = {
    accountId: "acc1",
    folderId: "INBOX",
    selectedId: openMessageId,
    allInbox: false,
    outbox: false,
    prefs: {
      snooze: true,
      gmailOpen: true,
      outlookOpen: true,
      accountExpanded: { acc1: true, __morrow_local__: true },
      collapsedFolders: { acc1: ["Ops"] },
    },
  };

  const ctx = {
    document: doc,
    $: (id) => doc.getElementById(id),
    state,
    mailAccountKey: "k1",
    folderRenderKey: "",
    folderNavKey: "",
    folderNavRestore: false,
    pendingFolderExpandMotion: false,
    sidebarAccountTreeCache: new Map(),
    sidebarUnreadFoldersOnly: false,
    mailAccounts: () => [account1, localAccount],
    foldersOf: (acc) => acc.folders || [],
    accountDelimiter: () => "/",
    folderManagementRecoveryBlocked: () => "",
    snoozedFolderVisible: () => true,
    folderTree: (list) => list.map((f) => ({ ...f, depth: f.parentId ? 1 : 0 })),
    sidebarFolderLabel: (f) => f.name,
    chipLabel: (f) => f.label || f.name,
    isVirtualMailbox: (f) => !!(f && f.type === "virtual"),
    canonicalFolderRole: (v) => String(v || "").toLowerCase(),
    folderCanNest: () => ({ ok: false, reason: "" }),
    folderIcon: () => "F",
    folderIconSvg: () => {
      const s = doc.createElement("span");
      s.className = "ico";
      return s;
    },
    folderCollapse: () => folderCollapse,
    folderProvider: () => "imap",
    accountFoldersExpanded: () => true,
    accountLabel: (a) => a.email || a.name,
    sidebarAccountIdentity: (a) => {
      const wrap = doc.createElement("span");
      const detail = doc.createElement("span");
      detail.className = "account-detail";
      detail.textContent = a.email || a.name;
      wrap.appendChild(detail);
      return wrap;
    },
    strokeIcon: () => doc.createElement("span"),
    MOVE_CHEVRON_DOWN: "M0 0",
    applyNestDrag: () => {},
    mirrorFolderTarget: () => {},
    folderRootDrop: () => {
      const d = doc.createElement("div");
      d.className = "root-drop";
      return d;
    },
    readFavoriteFolders: () => [{ accountId: "acc1", folderId: "UnknownBox" }],
    readFavoriteFoldersCollapsed: () => false,
    resolvedFavoriteFolders: () => {
      const matched = account1.folders.find((f) => f.id === "UnknownBox");
      const rawCount = matched ? Number(matched.unreadCount) : 0;
      const unreadCount = Number.isFinite(rawCount) && rawCount > 0 ? Math.floor(rawCount) : 0;
      return [{
        index: 0,
        accountId: "acc1",
        folderId: "UnknownBox",
        storedFolderId: "UnknownBox",
        providerId: "",
        available: true,
        account: account1,
        folder: matched,
        label: "UnknownBox",
        rawName: "UnknownBox",
        mailboxLabel: "duty@example.org",
        fullMailboxLabel: "duty@example.org",
        unreadCount,
        wellKnownName: "",
      }];
    },
    favoriteSectionHeading: () => {
      const btn = doc.createElement("button");
      btn.className = "favorites-heading";
      btn.dataset.navKey = "favorites";
      return btn;
    },
    openFavoriteFolderMenu: () => {},
    unpinFavoriteFolder: () => {},
    applyAllAccountMailChrome: () => {},
    applyOutboxChrome: () => {},
    inboxMatches: () => true,
    outboxMatches: () => true,
    allAccountSectionOpen: () => false,
    allAccountMailMatches: () => true,
    allAccountMailRow: () => {
      const btn = doc.createElement("button");
      btn.dataset.navKey = "all";
      return btn;
    },
    allAccountInboxRow: () => {
      const wrap = doc.createElement("div");
      const btn = doc.createElement("button");
      btn.dataset.navKey = "all-inbox";
      wrap.appendChild(btn);
      return wrap;
    },
    outboxMailRow: () => {
      const wrap = doc.createElement("div");
      const btn = doc.createElement("button");
      btn.dataset.navKey = "outbox";
      wrap.appendChild(btn);
      return wrap;
    },
    allAccountFlagRow: (kind) => {
      const wrap = doc.createElement("div");
      const btn = doc.createElement("button");
      btn.dataset.navKey = "all-" + kind;
      wrap.appendChild(btn);
      return wrap;
    },
    connectButton: () => doc.createElement("button"),
    motionApi: () => null,
    selectFolderFromControl: async () => {},
    showStatus: () => {},
    syncNow: () => { syncCalls += 1; },
  };

  const fnNames = [
    "folderFilterQuery",
    "sidebarFolderUnreadState",
    "sidebarUnreadFoldersActive",
    "syncSidebarUnreadFoldersToggle",
    "ensureSidebarUnreadFoldersControl",
    "setSidebarUnreadFoldersMode",
    "filterSidebarTree",
    "filterUnreadSidebarTree",
    "sidebarRowsFor",
    "syncFolderTwistNode",
    "folderTwistMark",
    "folderTwist",
    "markFolderNav",
    "applyFolderNavFocus",
    "sidebarAccountTreeSignature",
    "sidebarAccountModel",
    "sameDomSequence",
    "syncSidebarFolderRowBadges",
    "sidebarFolderRowElement",
    "sidebarAccountHeading",
    "favoriteFolderRowElement",
    "syncFavoriteRowsBadges",
    "paintSidebarFolderTree",
  ];
  vm.runInNewContext(fnNames.map((n) => extractFunction(appSource, n)).join("\n"), ctx);

  const toggle = ctx.ensureSidebarUnreadFoldersControl();
  assert.ok(toggle, "expected #folder-unread-only toggle button");
  assert.strictEqual(toggle.id, "folder-unread-only");
  assert.strictEqual(toggle.getAttribute("aria-pressed"), "false");
  assert.strictEqual(toggle.getAttribute("aria-controls"), "folders");

  // Initial full tree paint
  ctx.paintSidebarFolderTree();
  let folderButtons = nav.querySelectorAll(".folder").filter((b) => !b.classList.contains("favorite-folder"));
  assert.strictEqual(folderButtons.some((b) => b.dataset.folderId === "Quiet"), true, "Quiet visible in full mode");

  // Regression 1: Full tree mode must NOT show '?' or alter title/aria-label for unreadCount === undefined (SF-4 contract)
  const fullLocalBtn = folderButtons.find((b) => b.dataset.folderId === "saved");
  assert.ok(fullLocalBtn, "expected local folder in full tree mode");
  assert.strictEqual(fullLocalBtn.querySelector(".count").hidden, true, "full mode local undefined count must stay hidden");
  assert.strictEqual(fullLocalBtn.querySelector(".count").textContent, "", "full mode local undefined count must be empty");
  assert.strictEqual(fullLocalBtn.querySelector(".count").classList.contains("count-unknown"), false);
  assert.strictEqual(fullLocalBtn.title, "Saved. Stored on this computer. Right-click to manage.");
  assert.strictEqual(fullLocalBtn.getAttribute("aria-label"), "Saved. Local folder");

  const fullUnknownBtn = folderButtons.find((b) => b.dataset.folderId === "UnknownBox");
  assert.ok(fullUnknownBtn, "expected UnknownBox in full tree mode");
  assert.strictEqual(fullUnknownBtn.querySelector(".count").hidden, true, "full mode IMAP undefined count must stay hidden");
  assert.strictEqual(fullUnknownBtn.querySelector(".count").textContent, "");
  assert.strictEqual(fullUnknownBtn.querySelector(".count").classList.contains("count-unknown"), false);
  assert.doesNotMatch(fullUnknownBtn.title, /unread count unknown/i);
  assert.doesNotMatch(fullUnknownBtn.getAttribute("aria-label") || "", /unread count unknown/i);

  // Keyboard focus & toggle on
  toggle.focus();
  toggle.click();
  assert.strictEqual(toggle.getAttribute("aria-pressed"), "true");
  assert.strictEqual(syncCalls, 0, "toggling Unread folders must not trigger sync");
  assert.strictEqual(state.selectedId, openMessageId, "toggling Unread folders must not change open message");

  folderButtons = nav.querySelectorAll(".folder").filter((b) => !b.classList.contains("favorite-folder"));
  const visibleIds = folderButtons.map((b) => b.dataset.folderId);
  assert.deepStrictEqual(visibleIds, ["INBOX", "Ops", "Ops/Urgent", "UnknownBox", "saved"]);

  // Regression 2: Favorites pinned folder with unknown unreadCount (fav.unreadCount===0, fav.folder.unreadCount===undefined)
  // must remain visible in Unread folders mode with '?' badge and unknown accessible copy.
  const favButtons = nav.querySelectorAll("button.favorite-folder");
  assert.strictEqual(favButtons.length, 1, "pinned favorite with unknown unreadCount must be retained in Unread folders mode");
  const favUnknownCount = favButtons[0].querySelector(".count");
  assert.strictEqual(favUnknownCount.hidden, false, "favorite unknown count badge must be visible in Unread folders mode");
  assert.strictEqual(favUnknownCount.textContent, "?");
  assert.strictEqual(favUnknownCount.classList.contains("count-unknown"), true);
  assert.match(favButtons[0].getAttribute("aria-label") || "", /unread count unknown/i);

  // Verify active 0-unread folder has aria-current="true"
  const inboxBtn = folderButtons.find((b) => b.dataset.folderId === "INBOX");
  assert.strictEqual(inboxBtn.getAttribute("aria-current"), "true");

  // Verify unknown-count folder badge and accessible label are clearly distinct from 0
  const unknownBtn = folderButtons.find((b) => b.dataset.folderId === "UnknownBox");
  const unknownCount = unknownBtn.querySelector(".count");
  assert.strictEqual(unknownCount.hidden, false, "unknown count badge must be visible");
  assert.strictEqual(unknownCount.textContent, "?");
  assert.strictEqual(unknownCount.classList.contains("count-unknown"), true);
  assert.match(unknownBtn.getAttribute("aria-label"), /unread count unknown/i);

  // Verify zero-count active folder has hidden count badge (distinct from unknown)
  const inboxCount = inboxBtn.querySelector(".count");
  assert.strictEqual(inboxCount.hidden, true);
  assert.strictEqual(inboxCount.classList.contains("count-unknown"), false);

  // Regression 3: Focusing #folder-show-all must preserve focus across local unread-count re-paint
  const showAllDuringUnread = doc.getElementById("folder-show-all");
  assert.ok(showAllDuringUnread, "expected #folder-show-all in Unread folders mode");
  showAllDuringUnread.focus();
  account1.folders.find((f) => f.id === "Ops/Urgent").unreadCount = 3;
  ctx.paintSidebarFolderTree();
  assert.strictEqual(doc.activeElement, doc.getElementById("folder-show-all"), "focus must stay on #folder-show-all across unread-count re-paint");

  // Focus Ops/Urgent, then simulate local unread-count change dropping it to 0 and raising Quiet to 1
  folderButtons = nav.querySelectorAll(".folder").filter((b) => !b.classList.contains("favorite-folder"));
  const urgentBtn = folderButtons.find((b) => b.dataset.folderId === "Ops/Urgent");
  urgentBtn.focus();
  ctx.folderNavKey = urgentBtn.dataset.navKey;
  account1.folders.find((f) => f.id === "Ops/Urgent").unreadCount = 0;
  account1.folders.find((f) => f.id === "Quiet").unreadCount = 1;
  ctx.paintSidebarFolderTree();

  folderButtons = nav.querySelectorAll(".folder").filter((b) => !b.classList.contains("favorite-folder"));
  assert.deepStrictEqual(folderButtons.map((b) => b.dataset.folderId), ["INBOX", "UnknownBox", "Quiet", "saved"]);
  assert.notStrictEqual(doc.activeElement, doc.body, "focus must not drop to body when focused folder leaves unread tree");
  assert.strictEqual(nav.contains(doc.activeElement), true, "focus should remain inside #folders");

  // Drop all folders to 0 unread (including UnknownBox -> 0, Quiet -> 0, saved -> 0) and deselect account folder (e.g. All Account Mail)
  account1.folders.forEach((f) => { f.unreadCount = 0; });
  localAccount.folders.forEach((f) => { f.unreadCount = 0; });
  state.allInbox = true;
  ctx.paintSidebarFolderTree();
  const showAllBtn = doc.getElementById("folder-show-all");
  assert.ok(showAllBtn, "Show all folders button must be rendered in Unread folders mode");
  assert.match(showAllBtn.textContent, /Show all folders/i);

  // Restore UnknownBox & saved back to undefined, then activate Show all folders and verify cached rows + Favorites restore cleanly
  account1.folders.find((f) => f.id === "UnknownBox").unreadCount = undefined;
  localAccount.folders.find((f) => f.id === "saved").unreadCount = undefined;
  showAllBtn.focus();
  showAllBtn.click();
  assert.strictEqual(toggle.getAttribute("aria-pressed"), "false");
  assert.strictEqual(doc.activeElement, toggle, "focus should return to #folder-unread-only after Show all folders");
  assert.strictEqual(doc.getElementById("folder-show-all"), null, "Show all folders banner should clear in full tree mode");
  folderButtons = nav.querySelectorAll(".folder").filter((b) => !b.classList.contains("favorite-folder"));
  assert.strictEqual(folderButtons.some((b) => b.dataset.folderId === "Quiet"), true);
  const restoredLocal = folderButtons.find((b) => b.dataset.folderId === "saved");
  assert.strictEqual(restoredLocal.querySelector(".count").hidden, true, "restored full mode local row must hide count");
  assert.strictEqual(restoredLocal.querySelector(".count").textContent, "");
  assert.strictEqual(restoredLocal.title, "Saved. Stored on this computer. Right-click to manage.");
  assert.strictEqual(restoredLocal.getAttribute("aria-label"), "Saved. Local folder");
  const restoredFav = nav.querySelector("button.favorite-folder");
  assert.ok(restoredFav);
  assert.strictEqual(restoredFav.querySelector(".count").hidden, true, "restored full mode favorite must hide unknown count");
  assert.strictEqual(restoredFav.querySelector(".count").textContent, "");
  assert.doesNotMatch(restoredFav.getAttribute("aria-label") || "", /unread count unknown/i);
});

// 3. CSS & A11y rules check
check("renderer/app.css defines >=24px hit targets, WCAG AA :focus-visible, and .count-unknown styling", () => {
  assert.match(appCss, /\.folder-unread-toggle\b/, "missing .folder-unread-toggle rule");
  assert.match(appCss, /\.folder-unread-toggle\[aria-pressed="true"\]/, "missing active aria-pressed style");
  assert.match(appCss, /\.folder-unread-toggle:focus-visible/, "missing .folder-unread-toggle:focus-visible rule");
  assert.match(appCss, /\.folder-show-all:focus-visible/, "missing .folder-show-all:focus-visible rule");
  assert.match(appCss, /\.count\.count-unknown\b/, "missing .count.count-unknown rule");

  const toggleBlock = appCss.match(/\.folder-unread-toggle\s*\{([^}]*)\}/);
  assert.ok(toggleBlock, "missing .folder-unread-toggle block");
  const minH = toggleBlock[1].match(/min-height\s*:\s*(\d+)px/);
  const minW = toggleBlock[1].match(/min-width\s*:\s*(\d+)px/);
  assert.ok(minH && Number(minH[1]) >= 24, ".folder-unread-toggle min-height must be >= 24px");
  assert.ok(minW && Number(minW[1]) >= 24, ".folder-unread-toggle min-width must be >= 24px");
});

// 4. Features ADR files check
check("Features ADR manifests exist and match between renderer/features and scripts/check-boot-path/features", () => {
  const featPath = path.join(root, "renderer/features/900-unread-folders-sidebar.json");
  const expPath = path.join(root, "scripts/check-boot-path/features/900-unread-folders-sidebar.json");
  assert.ok(fs.existsSync(featPath), "missing renderer/features/900-unread-folders-sidebar.json");
  assert.ok(fs.existsSync(expPath), "missing scripts/check-boot-path/features/900-unread-folders-sidebar.json");
  const feat = JSON.parse(fs.readFileSync(featPath, "utf8"));
  const exp = JSON.parse(fs.readFileSync(expPath, "utf8"));
  assert.deepStrictEqual(exp, [feat.id, feat.title, feat.category, feat.blurb]);
  assert.strictEqual(feat.id, "unread-folders-sidebar");
});

if (failures.length) {
  console.error(`\n${failures.length} check(s) failed.`);
  process.exit(1);
}
console.log("\nAll unread-folders sidebar checks passed.");
