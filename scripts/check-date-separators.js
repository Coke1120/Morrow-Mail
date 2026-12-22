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
const displayFormat = require("../shared/display-format");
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
    if (ch === "/" && next === "/") { inLineComment = true; i += 1; continue; }
    if (ch === "/" && next === "*") { inBlockComment = true; i += 1; continue; }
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
}

class FakeElement {
  constructor(tagName) {
    this.tagName = String(tagName || "div").toUpperCase();
    this.children = [];
    this.parentElement = null;
    this.attributes = new Map();
    this.dataset = {};
    this._className = "";
    this.classList = new FakeClassList(this);
    this._textContent = "";
    this.hidden = false;
    this.checked = false;
    this.disabled = false;
    this.title = "";
    this.id = "";
    this.listeners = new Map();
    this.style = {
      setProperty() {},
      removeProperty() {},
    };
  }
  get className() {
    return this._className;
  }
  set className(val) {
    this._className = String(val || "");
    this.classList._syncFromString(this._className);
  }
  get textContent() {
    if (this.children.length === 0) return this._textContent;
    return this.children.map((c) => c.textContent).join("");
  }
  set textContent(val) {
    this.children = [];
    this._textContent = val == null ? "" : String(val);
  }
  get firstElementChild() {
    return this.children[0] || null;
  }
  get nextElementSibling() {
    if (!this.parentElement) return null;
    const idx = this.parentElement.children.indexOf(this);
    return idx >= 0 ? (this.parentElement.children[idx + 1] || null) : null;
  }
  setAttribute(name, value) {
    const v = String(value);
    this.attributes.set(name, v);
    if (name === "id") this.id = v;
    if (name === "class") this.className = v;
    if (name.startsWith("data-")) {
      const camel = name.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      this.dataset[camel] = v;
    }
  }
  getAttribute(name) {
    return this.attributes.has(name) ? this.attributes.get(name) : null;
  }
  removeAttribute(name) {
    this.attributes.delete(name);
    if (name.startsWith("data-")) {
      const camel = name.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      delete this.dataset[camel];
    }
  }
  hasAttribute(name) {
    return this.attributes.has(name);
  }
  appendChild(node) {
    if (node.parentElement) node.remove();
    node.parentElement = this;
    this.children.push(node);
    return node;
  }
  append(...nodes) {
    for (const node of nodes) {
      if (typeof node === "string") this._textContent += node;
      else if (node) this.appendChild(node);
    }
  }
  prepend(node) {
    return this.insertBefore(node, this.children[0] || null);
  }
  insertBefore(node, ref) {
    if (node.parentElement) node.remove();
    node.parentElement = this;
    if (!ref) {
      this.children.push(node);
      return node;
    }
    const idx = this.children.indexOf(ref);
    if (idx < 0) this.children.push(node);
    else this.children.splice(idx, 0, node);
    return node;
  }
  remove() {
    if (!this.parentElement) return;
    const idx = this.parentElement.children.indexOf(this);
    if (idx >= 0) this.parentElement.children.splice(idx, 1);
    this.parentElement = null;
  }
  replaceWith(node) {
    if (!this.parentElement) return;
    const parent = this.parentElement;
    const idx = parent.children.indexOf(this);
    if (node.parentElement) node.remove();
    node.parentElement = parent;
    parent.children[idx] = node;
    this.parentElement = null;
  }
  contains(node) {
    let cur = node;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parentElement;
    }
    return false;
  }
  matches(selector) {
    for (const raw of selector.split(",").map((s) => s.trim()).filter(Boolean)) {
      if (matchSimple(this, raw)) return true;
    }
    return false;
  }
  closest(selector) {
    let cur = this;
    while (cur) {
      if (cur.matches(selector)) return cur;
      cur = cur.parentElement;
    }
    return null;
  }
  querySelectorAll(selector) {
    const out = [];
    const scopeDirect = selector.trim().startsWith(":scope >");
    if (scopeDirect) {
      const sub = selector.trim().slice(":scope >".length).trim();
      for (const child of this.children) {
        if (child.matches(sub)) out.push(child);
      }
      return out;
    }
    const walk = (node) => {
      for (const child of node.children) {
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
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  dispatchEvent(event) {
    const evt = {
      type: event.type,
      target: event.target || this,
      shiftKey: !!event.shiftKey,
      ctrlKey: !!event.ctrlKey,
      metaKey: !!event.metaKey,
      altKey: !!event.altKey,
      key: event.key || "",
      detail: event.detail || 0,
      defaultPrevented: false,
      preventDefault() { this.defaultPrevented = true; },
      stopPropagation() {},
    };
    for (const fn of this.listeners.get(evt.type) || []) fn(evt);
    return !evt.defaultPrevented;
  }
  click() {
    this.dispatchEvent({ type: "click", target: this });
  }
  focus() {
    this._ownerDoc.activeElement = this;
  }
  scrollIntoView() {}
}

function matchSimple(el, sel) {
  if (sel.includes(" ")) {
    const parts = sel.split(/\s+/).filter(Boolean);
    const last = parts[parts.length - 1];
    if (!matchSimple(el, last)) return false;
    let cur = el.parentElement;
    for (let i = parts.length - 2; i >= 0; i -= 1) {
      while (cur && !matchSimple(cur, parts[i])) cur = cur.parentElement;
      if (!cur) return false;
      cur = cur.parentElement;
    }
    return true;
  }
  const attrMatches = [...sel.matchAll(/\[([^\]=]+)(?:="([^"]*)")?\]/g)];
  const stripped = sel.replace(/\[[^\]]+\]/g, "");
  const parts = stripped.split(/(?=[.#])/);
  for (const part of parts) {
    if (!part) continue;
    if (part.startsWith(".")) {
      if (!el.classList.contains(part.slice(1))) return false;
    } else if (part.startsWith("#")) {
      if (el.id !== part.slice(1)) return false;
    } else {
      if (el.tagName.toLowerCase() !== part.toLowerCase()) return false;
    }
  }
  for (const [, attr, val] of attrMatches) {
    if (val === undefined) {
      if (!el.hasAttribute(attr)) return false;
    } else if (el.getAttribute(attr) !== val) {
      return false;
    }
  }
  return true;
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

// 1. Static HTML, CSS, security, and Features ADR checks
check("HTML exposes date separator toggle in #mail-view-menu and #settings-mail", () => {
  assert.match(indexHtml, /id="mail-view-date-separators"/);
  assert.match(indexHtml, /role="menuitemcheckbox"[^>]*id="mail-view-date-separators"|id="mail-view-date-separators"[^>]*role="menuitemcheckbox"/);
  assert.match(indexHtml, /id="pref-date-separators"/);
});

check("CSS defines .mail-date-separator with dark mode, compact-list, non-selectable, and forced-colors", () => {
  assert.match(appCss, /\.mail-date-separator\b/);
  assert.match(appCss, /\.mail-date-separator[\s\S]*?user-select:\s*none/);
  assert.match(appCss, /@media\s*\(\s*forced-colors:\s*active\s*\)[\s\S]*?\.mail-date-separator/);
});

check("Date separator helpers in renderer/app.js avoid innerHTML and inline style", () => {
  const fns = [
    "readMailDateSeparators",
    "setMailDateSeparators",
    "mailDateSeparatorGroup",
    "mailDateSeparatorsActive",
    "createMailDateSeparator",
    "repaintMailDateSeparators",
  ];
  for (const name of fns) {
    const src = extractFunction(appSource, name);
    assert.ok(!/\.innerHTML\b/.test(src), `${name} must not use innerHTML`);
    assert.ok(!/\.style\b/.test(src), `${name} must not use inline style`);
  }
});

check("Features ADR manifests exist and pass readExpectedFeatures() 4-tuple validation", () => {
  const rendererFeaturePath = path.join(root, "renderer/features/900-mail-date-separators.json");
  const bootFeaturePath = path.join(root, "scripts/check-boot-path/features/900-mail-date-separators.json");
  assert.ok(fs.existsSync(rendererFeaturePath), "missing renderer/features/900-mail-date-separators.json");
  assert.ok(fs.existsSync(bootFeaturePath), "missing scripts/check-boot-path/features/900-mail-date-separators.json");
  const rendererJson = JSON.parse(fs.readFileSync(rendererFeaturePath, "utf8"));
  const bootJson = JSON.parse(fs.readFileSync(bootFeaturePath, "utf8"));
  assert.ok(!Array.isArray(rendererJson) && rendererJson.id === "mail-date-separators");
  assert.ok(Array.isArray(bootJson) && bootJson.length === 4 && bootJson[0] === "mail-date-separators");
  assert.equal(bootJson[1], rendererJson.title);
  assert.equal(bootJson[2], rendererJson.category);
  assert.equal(bootJson[3], rendererJson.blurb);
  const expected = readExpectedFeatures();
  assert.ok(expected.some((row) => row[0] === "mail-date-separators"), "readExpectedFeatures() must include mail-date-separators");
});

// 2. Runtime sandbox verification of extracted production functions
function buildSandbox(initialStorage = {}) {
  const store = new Map(Object.entries(initialStorage));
  const localStorage = {
    getItem(k) { return store.has(k) ? store.get(k) : null; },
    setItem(k, v) { store.set(k, String(v)); },
    removeItem(k) { store.delete(k); },
  };
  const elements = new Map();
  const doc = {
    activeElement: null,
    createElement(tag) {
      const el = new FakeElement(tag);
      el._ownerDoc = doc;
      return el;
    },
    getElementById(id) { return elements.get(id) || null; },
    querySelector(sel) {
      for (const el of elements.values()) {
        if (el.matches(sel)) return el;
      }
      return null;
    },
    querySelectorAll(sel) {
      const out = [];
      for (const el of elements.values()) {
        if (el.matches(sel)) out.push(el);
      }
      return out;
    },
    addEventListener() {},
  };
  const reg = (id, tag = "div") => {
    const el = doc.createElement(tag);
    el.id = id;
    elements.set(id, el);
    return el;
  };
  const messagesEl = reg("messages", "div");
  const listEl = reg("message-list", "div");
  messagesEl.appendChild(listEl);
  const columnHeader = doc.createElement("div");
  columnHeader.className = "mail-list-columns";
  listEl.appendChild(columnHeader);

  const viewBtn = reg("mail-view-date-separators", "button");
  viewBtn.setAttribute("role", "menuitemcheckbox");
  viewBtn.setAttribute("aria-checked", "false");
  const prefCheckbox = reg("pref-date-separators", "input");
  const listTitle = reg("list-title", "h2");

  const ctx = {
    console,
    Date,
    Set,
    Map,
    JSON,
    String,
    Number,
    Array,
    Object,
    RegExp,
    Math,
    localStorage,
    document: doc,
    window: { localStorage, addEventListener() {} },
    morrowDisplayFormat: displayFormat,
    $: (id) => doc.getElementById(id),
    state: {
      view: "mail",
      accountId: "acc1",
      folderId: "inbox",
      query: "",
      allInbox: false,
      outbox: false,
      outboxError: false,
      listLoading: false,
      listOffset: 0,
      listScope: "inbox",
      accounts: [{ id: "acc1", email: "user@example.com" }],
      emails: [],
      selectedIds: [],
      selectionAnchor: "",
      listSort: { sortBy: "date", sortDirection: "desc" },
      prefs: {
        compactList: true,
        timeFormat: "24h",
        dateFormat: "yyyy-mm-dd",
        dateSeparators: false,
        mailView: { layout: "right", listHeight: 320 },
      },
    },
    messageRows: new Map(),
    visibleMessageRows: new Map(),
    mailListDelegationState: new WeakMap(),
    optimisticRemovals: new Set(),
    filterSelection: new Map(),
    displayedListFilter: "",
    listMotionKey: "",
    listOpenKey: "",
    pendingOpenId: null,
    mailListDateDay: "",
    lastFocusedMailRow: null,
    lastRowPointerClick: null,
    cancelMailColumnResize() {},
    applyMailView() {},
    paintSyncControl() {},
    paintListPaging() {},
    rememberLoadedSelection() {},
    paintMailListColumns() { return columnHeader; },
    selectedAccount() { return ctx.state.accounts[0]; },
    foldersOf() { return [{ id: "inbox", name: "Inbox" }]; },
    chipLabel(f) { return f ? f.name : "Messages"; },
    allAccountMailTitle() { return "All Account Mail"; },
    renderChips() {},
    paintToMeFilter() {},
    chipFolders() { return []; },
    currentListFilter() { return ""; },
    shownEmails() { return ctx.state.emails.slice(); },
    paintSearchCoverage() {},
    paintSenderFilterBar() {},
    createCenterLoader() { return doc.createElement("div"); },
    buildMailListEmptyState() {
      const p = doc.createElement("p");
      p.className = "empty";
      p.textContent = "No messages";
      return p;
    },
    visibleMailColumns() { return ["date", "sender", "subject"]; },
    mailAccounts() { return ctx.state.accounts; },
    retrievalFolderPaths() { return new Map(); },
    accountLabel(a) { return a.email; },
    searchPreviewLine() { return ""; },
    matchedAttachmentSummary() { return ""; },
    readerCurrentId() { return ""; },
    syncRowActionIcons() {},
    syncRowOpeningState() { return false; },
    paintRowStar() {},
    paintSelectionBar() {},
    paintDraftRecipients() {},
    motionApi() { return null; },
    aggregateMailView() { return ""; },
    effectiveMailViewLayout() { return "right"; },
    keepUnreadFromMailList() { return false; },
    checkpointReaderHistory() {},
    openMessage() { return Promise.resolve(); },
    openSenderReader() {},
    showStatus() {},
    guard(fn) { return fn(); },
    messageRow(email) {
      const row = doc.createElement("div");
      row.className = "message-row";
      row.mailMessage = email;
      const btn = doc.createElement("button");
      btn.className = "message";
      btn.setAttribute("data-testid", "mail-list-message-row");
      const when = doc.createElement("span");
      when.setAttribute("data-mail-column", "date");
      when.textContent = ctx.mailListDateText(email.date ? new Date(email.date) : null);
      const subj = doc.createElement("span");
      subj.className = "subject";
      subj.textContent = email.subject || "";
      btn.append(when, subj);
      const chk = doc.createElement("button");
      chk.className = "row-check";
      chk.setAttribute("aria-checked", "false");
      row.append(chk, btn);
      return row;
    },
  };

  vm.createContext(ctx);
  const fnNames = [
    "displayStamp",
    "nextRow",
    "selectionIds",
    "listClickSelection",
    "toggleSelectionId",
    "selectAllVisible",
    "clearListSelection",
    "pruneSelection",
    "mailListDateText",
    "readMailDateSeparators",
    "paintMailDateSeparatorsControl",
    "setMailDateSeparators",
    "mailDateSeparatorsActive",
    "mailDateSeparatorGroup",
    "createMailDateSeparator",
    "repaintMailDateSeparators",
    "refreshMailListDates",
    "paintMessageRowSelection",
    "commitSelection",
    "ensureMailListDelegation",
    "renderList",
    "messageButtons",
    "moveCursor",
  ];
  const bundle = fnNames.map((name) => extractFunction(appSource, name)).join("\n\n");
  vm.runInContext(bundle, ctx, { filename: "renderer-date-separators-subset.js" });
  return { ctx, listEl, viewBtn, prefCheckbox, store };
}

function localIso(year, month, day, hour, minute) {
  return new Date(year, month - 1, day, hour, minute, 0, 0).toISOString();
}

check("Default off, toggle persistence, and control sync", () => {
  const { ctx, listEl, viewBtn, prefCheckbox, store } = buildSandbox();
  ctx.state.emails = [
    { id: "m1", accountId: "acc1", folderId: "inbox", subject: "Morning", date: localIso(2026, 12, 22, 9, 0) },
    { id: "m2", accountId: "acc1", folderId: "inbox", subject: "Earlier", date: localIso(2026, 12, 21, 18, 0) },
  ];
  assert.equal(ctx.readMailDateSeparators(), false);
  ctx.renderList();
  assert.equal(listEl.querySelectorAll(".mail-date-separator").length, 0);

  ctx.setMailDateSeparators(true);
  assert.equal(store.get("morrow.mailDateSeparators"), "true");
  assert.equal(viewBtn.getAttribute("aria-checked"), "true");
  assert.equal(prefCheckbox.checked, true);
  assert.equal(listEl.querySelectorAll(".mail-date-separator").length, 2);

  ctx.setMailDateSeparators(false);
  assert.equal(store.get("morrow.mailDateSeparators"), "false");
  assert.equal(viewBtn.getAttribute("aria-checked"), "false");
  assert.equal(prefCheckbox.checked, false);
  assert.equal(listEl.querySelectorAll(".mail-date-separator").length, 0);
});

check("Chronological desc & asc across local midnight, equal timestamps, and invalid dates", () => {
  const { ctx, listEl } = buildSandbox({ "morrow.mailDateSeparators": "true" });
  ctx.state.prefs.dateSeparators = ctx.readMailDateSeparators();
  ctx.state.prefs.dateFormat = "yyyy-mm-dd";

  const rowsDesc = [
    { id: "d2-a", accountId: "acc1", folderId: "inbox", subject: "After midnight", date: localIso(2026, 11, 10, 0, 5) },
    { id: "d1-a", accountId: "acc1", folderId: "inbox", subject: "Before midnight A", date: localIso(2026, 11, 9, 23, 55) },
    { id: "d1-b", accountId: "acc1", folderId: "inbox", subject: "Before midnight B (equal ts)", date: localIso(2026, 11, 9, 23, 55) },
    { id: "inv-1", accountId: "acc1", folderId: "inbox", subject: "Bad date", date: "not-a-date" },
    { id: "inv-2", accountId: "acc1", folderId: "inbox", subject: "Missing date", date: "" },
  ];
  ctx.state.listSort = { sortBy: "date", sortDirection: "desc" };
  ctx.state.emails = rowsDesc;
  ctx.renderList();

  const seqDesc = listEl.children
    .filter((el) => el.classList.contains("mail-date-separator") || el.classList.contains("message-row"))
    .map((el) => (el.classList.contains("mail-date-separator")
      ? `SEP:${el.dataset.dateGroup}:${el.textContent}`
      : `ROW:${el.mailMessage.id}`));

  assert.deepEqual(seqDesc, [
    "SEP:2026-11-10:2026-11-10",
    "ROW:d2-a",
    "SEP:2026-11-09:2026-11-09",
    "ROW:d1-a",
    "ROW:d1-b",
    "SEP:invalid:No date",
    "ROW:inv-1",
    "ROW:inv-2",
  ]);

  // Oldest-first (asc)
  ctx.state.listSort = { sortBy: "date", sortDirection: "asc" };
  ctx.state.emails = [rowsDesc[3], rowsDesc[4], rowsDesc[1], rowsDesc[2], rowsDesc[0]];
  ctx.renderList();

  const seqAsc = listEl.children
    .filter((el) => el.classList.contains("mail-date-separator") || el.classList.contains("message-row"))
    .map((el) => (el.classList.contains("mail-date-separator")
      ? `SEP:${el.dataset.dateGroup}:${el.textContent}`
      : `ROW:${el.mailMessage.id}`));

  assert.deepEqual(seqAsc, [
    "SEP:invalid:No date",
    "ROW:inv-1",
    "ROW:inv-2",
    "SEP:2026-11-09:2026-11-09",
    "ROW:d1-a",
    "ROW:d1-b",
    "SEP:2026-11-10:2026-11-10",
    "ROW:d2-a",
  ]);
});

check("Repeats first-group heading on every page and preserves page-local grouping", () => {
  const { ctx, listEl } = buildSandbox({ "morrow.mailDateSeparators": "true" });
  ctx.state.prefs.dateSeparators = true;
  ctx.state.prefs.dateFormat = "yyyy-mm-dd";
  ctx.state.listSort = { sortBy: "date", sortDirection: "desc" };

  // Page 1 ends on 2026-11-09
  ctx.state.listOffset = 0;
  ctx.state.emails = [
    { id: "p1-1", accountId: "acc1", folderId: "inbox", subject: "P1 Nov 10", date: localIso(2026, 11, 10, 12, 0) },
    { id: "p1-2", accountId: "acc1", folderId: "inbox", subject: "P1 Nov 09", date: localIso(2026, 11, 9, 20, 0) },
  ];
  ctx.renderList();
  assert.deepEqual(
    listEl.querySelectorAll(".mail-date-separator").map((el) => el.dataset.dateGroup),
    ["2026-11-10", "2026-11-09"],
  );

  // Page 2 starts on 2026-11-09 (same day as end of Page 1) -> must repeat 2026-11-09 heading!
  ctx.state.listOffset = 200;
  ctx.state.emails = [
    { id: "p2-1", accountId: "acc1", folderId: "inbox", subject: "P2 Nov 09", date: localIso(2026, 11, 9, 8, 0) },
    { id: "p2-2", accountId: "acc1", folderId: "inbox", subject: "P2 Nov 08", date: localIso(2026, 11, 8, 15, 0) },
  ];
  ctx.renderList();
  const seps = listEl.querySelectorAll(".mail-date-separator");
  assert.deepEqual(seps.map((el) => el.dataset.dateGroup), ["2026-11-09", "2026-11-08"]);
  assert.equal(listEl.children[1], seps[0], "First group on Page 2 must immediately follow .mail-list-columns");
});

check("Non-date sorting and Outbox omit all date separators", () => {
  const { ctx, listEl } = buildSandbox({ "morrow.mailDateSeparators": "true" });
  ctx.state.prefs.dateSeparators = true;
  ctx.state.emails = [
    { id: "s1", accountId: "acc1", folderId: "inbox", subject: "Alpha", date: localIso(2026, 11, 10, 12, 0) },
    { id: "s2", accountId: "acc1", folderId: "inbox", subject: "Beta", date: localIso(2026, 11, 9, 12, 0) },
  ];

  for (const sortBy of ["subject", "sender", "recipient"]) {
    ctx.state.outbox = false;
    ctx.state.listSort = { sortBy, sortDirection: "asc" };
    ctx.renderList();
    assert.equal(listEl.querySelectorAll(".mail-date-separator").length, 0, `sortBy=${sortBy} must omit separators`);
    assert.equal(listEl.querySelectorAll(".message-row").length, 2);
  }

  ctx.state.listSort = { sortBy: "date", sortDirection: "desc" };
  ctx.state.outbox = true;
  ctx.renderList();
  assert.equal(listEl.querySelectorAll(".mail-date-separator").length, 0, "outbox must omit separators");
});

check("Headings are non-selectable, preserve Shift-click range selection, counts, and keyboard cursor", () => {
  const { ctx, listEl } = buildSandbox({ "morrow.mailDateSeparators": "true" });
  ctx.state.prefs.dateSeparators = true;
  ctx.state.listSort = { sortBy: "date", sortDirection: "desc" };
  ctx.state.emails = [
    { id: "r0", accountId: "acc1", folderId: "inbox", subject: "Row 0", date: localIso(2026, 11, 12, 10, 0) },
    { id: "r1", accountId: "acc1", folderId: "inbox", subject: "Row 1", date: localIso(2026, 11, 11, 10, 0) },
    { id: "r2", accountId: "acc1", folderId: "inbox", subject: "Row 2", date: localIso(2026, 11, 11, 9, 0) },
    { id: "r3", accountId: "acc1", folderId: "inbox", subject: "Row 3", date: localIso(2026, 11, 10, 10, 0) },
  ];
  ctx.renderList();

  const seps = listEl.querySelectorAll(".mail-date-separator");
  assert.equal(seps.length, 3);
  for (const sep of seps) {
    assert.equal(sep.getAttribute("tabindex"), null, "separator must not be focusable");
    assert.equal(sep.querySelector("button.message"), null, "separator must not contain button.message");
    listEl.dispatchEvent({ type: "click", target: sep });
    listEl.dispatchEvent({ type: "click", target: sep, shiftKey: true });
    listEl.dispatchEvent({ type: "click", target: sep, ctrlKey: true });
  }
  assert.deepEqual(Array.from(ctx.state.selectedIds), [], "clicking separators must never select anything");

  const buttons = ctx.messageButtons();
  assert.equal(buttons.length, 4, "messageButtons() must return only the 4 message buttons");

  // Click r0 to anchor, then Shift-click r3 across 3 date separators -> selects all 4 rows cleanly.
  listEl.dispatchEvent({ type: "click", target: buttons[0] });
  assert.equal(ctx.state.selectionAnchor, "r0");
  listEl.dispatchEvent({ type: "click", target: buttons[3], shiftKey: true });
  assert.deepEqual(Array.from(ctx.state.selectedIds), ["r0", "r1", "r2", "r3"]);
  // Select-all visible matches exact 4 message IDs (never separators).
  assert.deepEqual(Array.from(ctx.selectAllVisible(ctx.shownEmails().map((m) => m.id)).ids), ["r0", "r1", "r2", "r3"]);

  // Keyboard cursor moves cleanly from r0 -> r1 -> r2 -> r3 skipping separators.
  buttons[0].focus();
  ctx.moveCursor(1);
  assert.equal(ctx.document.activeElement, buttons[1]);
  ctx.moveCursor(1);
  assert.equal(ctx.document.activeElement, buttons[2]);
  ctx.moveCursor(1);
  assert.equal(ctx.document.activeElement, buttons[3]);
});

check("Date-format change and local midnight rollover repaint headings immediately", () => {
  const { ctx, listEl } = buildSandbox({ "morrow.mailDateSeparators": "true" });
  ctx.state.prefs.dateSeparators = true;
  ctx.state.prefs.dateFormat = "yyyy-mm-dd";
  ctx.state.listSort = { sortBy: "date", sortDirection: "desc" };
  ctx.state.emails = [
    { id: "f1", accountId: "acc1", folderId: "inbox", subject: "Oct 22", date: localIso(2026, 10, 22, 14, 0) },
  ];
  ctx.renderList();
  assert.equal(listEl.querySelector(".mail-date-separator").textContent, "2026-10-22");

  ctx.state.prefs.dateFormat = "dd/mm/yyyy";
  ctx.renderList();
  assert.equal(listEl.querySelector(".mail-date-separator").textContent, "22/10/2026");

  ctx.state.prefs.dateFormat = "d mmm yyyy";
  ctx.renderList();
  assert.equal(listEl.querySelector(".mail-date-separator").textContent, "22 Oct 2026");

  // Local midnight rollover: on 2026-10-22 it is Today, on 2026-10-23 it becomes Yesterday.
  ctx.mailListDateDay = "";
  ctx.refreshMailListDates(new Date(2026, 9, 22, 23, 59, 0));
  assert.equal(listEl.querySelector(".mail-date-separator").textContent, "Today · 22 Oct 2026");
  ctx.refreshMailListDates(new Date(2026, 9, 23, 0, 1, 0));
  assert.equal(listEl.querySelector(".mail-date-separator").textContent, "Yesterday · 22 Oct 2026");
});

if (failures.length) {
  console.error(`\n${failures.length} check(s) failed.`);
  process.exit(1);
}
console.log("\nAll date separator checks passed.");
