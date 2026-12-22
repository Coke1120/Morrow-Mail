#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { readExpectedFeatures } = require("./check-boot-path/feature-catalog");

const root = path.resolve(__dirname, "..");
const appSource = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8").replace(/\r\n/g, "\n");
const appCss = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8").replace(/\r\n/g, "\n");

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

function extractConstBlock(source, name) {
  const match = new RegExp(`const\\s+${name}\\s*=\\s*\\[`).exec(source);
  assert.ok(match, `expected const ${name} in renderer/app.js`);
  const start = match.index;
  const end = source.indexOf("];", start);
  assert.ok(end > start, `expected closing ]; for ${name}`);
  return source.slice(start, end + 2);
}

class FakeClassList {
  constructor(el) {
    this.el = el;
    this._set = new Set();
  }
  add(...names) {
    for (const n of names) if (n) this._set.add(n);
    this.el._className = [...this._set].join(" ");
  }
  remove(...names) {
    for (const n of names) this._set.delete(n);
    this.el._className = [...this._set].join(" ");
  }
  toggle(name, force) {
    const on = force === undefined ? !this._set.has(name) : !!force;
    if (on) this._set.add(name);
    else this._set.delete(name);
    this.el._className = [...this._set].join(" ");
    return on;
  }
  contains(name) {
    return this._set.has(name);
  }
}

class FakeElement {
  constructor(tagName, ownerDocument, id = "") {
    this.tagName = String(tagName).toUpperCase();
    this.ownerDocument = ownerDocument;
    this._id = id;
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
    this.type = "";
    this.title = "";
    this.value = "";
    this._textContent = "";
    this._listeners = new Map();
    this.innerHTMLWriteCount = 0;
    if (id) ownerDocument._byId.set(id, this);
  }
  get id() { return this._id; }
  set id(val) {
    if (this._id && this.ownerDocument._byId.get(this._id) === this) {
      this.ownerDocument._byId.delete(this._id);
    }
    this._id = String(val || "");
    if (this._id) this.ownerDocument._byId.set(this._id, this);
  }
  get className() { return this._className; }
  set className(val) {
    this._className = String(val || "");
    this.classList._set = new Set(this._className.split(/\s+/).filter(Boolean));
  }
  get parentElement() { return this.parentNode; }
  get nextSibling() {
    if (!this.parentNode) return null;
    const idx = this.parentNode.children.indexOf(this);
    return idx >= 0 ? (this.parentNode.children[idx + 1] || null) : null;
  }
  get textContent() {
    if (this.childNodes.length) {
      return this.childNodes.map((n) => (typeof n === "string" ? n : n.textContent)).join("");
    }
    return this._textContent;
  }
  set textContent(val) {
    this.childNodes = [];
    this.children = [];
    this._textContent = String(val ?? "");
  }
  get innerHTML() { return ""; }
  set innerHTML(_val) {
    this.innerHTMLWriteCount += 1;
    throw new Error("innerHTML assignment is forbidden in attachment search/filter UI");
  }
  setAttribute(name, value) {
    const val = String(value);
    this.attributes.set(name, val);
    if (name === "id") this.id = val;
    if (name === "class") this.className = val;
  }
  getAttribute(name) {
    return this.attributes.has(name) ? this.attributes.get(name) : null;
  }
  removeAttribute(name) {
    this.attributes.delete(name);
  }
  appendChild(node) {
    if (typeof node === "string") {
      this.childNodes.push(node);
      return node;
    }
    if (node.parentNode) {
      const idx = node.parentNode.children.indexOf(node);
      if (idx >= 0) node.parentNode.children.splice(idx, 1);
      const cidx = node.parentNode.childNodes.indexOf(node);
      if (cidx >= 0) node.parentNode.childNodes.splice(cidx, 1);
    }
    node.parentNode = this;
    this.childNodes.push(node);
    if (node instanceof FakeElement) this.children.push(node);
    return node;
  }
  insertBefore(node, ref) {
    if (!ref) return this.appendChild(node);
    node.parentNode = this;
    const idx = this.children.indexOf(ref);
    if (idx >= 0) this.children.splice(idx, 0, node);
    else this.children.push(node);
    const cidx = this.childNodes.indexOf(ref);
    if (cidx >= 0) this.childNodes.splice(cidx, 0, node);
    else this.childNodes.push(node);
    return node;
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node !== null && node !== undefined && node !== false) this.appendChild(node);
    }
  }
  prepend(node) {
    return this.insertBefore(node, this.children[0] || null);
  }
  replaceChildren(...nodes) {
    this.children = [];
    this.childNodes = [];
    this.append(...nodes);
  }
  remove() {
    if (!this.parentNode) return;
    const idx = this.parentNode.children.indexOf(this);
    if (idx >= 0) this.parentNode.children.splice(idx, 1);
    const cidx = this.parentNode.childNodes.indexOf(this);
    if (cidx >= 0) this.parentNode.childNodes.splice(cidx, 1);
    this.parentNode = null;
  }
  addEventListener(type, fn) {
    if (!this._listeners.has(type)) this._listeners.set(type, []);
    this._listeners.get(type).push(fn);
  }
  click() {
    for (const fn of this._listeners.get("click") || []) fn({ target: this, currentTarget: this });
  }
  querySelectorAll(selector) {
    const out = [];
    const visit = (el) => {
      for (const child of el.children) {
        if (matchesSimpleSelector(child, selector)) out.push(child);
        visit(child);
      }
    };
    visit(this);
    return out;
  }
  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }
}

function matchesSimpleSelector(el, selector) {
  const parts = String(selector || "").split(",").map((s) => s.trim()).filter(Boolean);
  return parts.some((part) => {
    if (part.startsWith("#")) return el.id === part.slice(1);
    if (part.startsWith("[data-action=")) {
      const val = part.slice(13, -1).replace(/^["']|["']$/g, "");
      return el.getAttribute("data-action") === val;
    }
    if (part.includes(".")) {
      const [tag, ...classes] = part.split(".");
      if (tag && el.tagName !== tag.toUpperCase()) return false;
      return classes.every((c) => el.classList.contains(c));
    }
    return el.tagName === part.toUpperCase();
  });
}

function createFakeDocument() {
  const doc = {
    _byId: new Map(),
    createElement(tag) { return new FakeElement(tag, doc); },
    createTextNode(text) { return String(text); },
    getElementById(id) { return doc._byId.get(id) || null; },
  };
  return doc;
}

async function runTests() {
  const doc = createFakeDocument();
  const listHead = doc.createElement("div");
  const listFilterBar = doc.createElement("div");
  listFilterBar.className = "list-filter";
  const hasFilesBtn = doc.createElement("button");
  hasFilesBtn.id = "list-has-files";
  const toMeBtn = doc.createElement("button");
  toMeBtn.id = "list-to-me";
  listFilterBar.append(toMeBtn, hasFilesBtn);
  listHead.append(listFilterBar);

  const loadListCalls = [];
  const renderListCalls = [];
  const state = {
    accounts: [{ id: "acc1", email: "user@example.com" }],
    accountId: "acc1",
    folderId: "inbox",
    allInbox: false,
    outbox: false,
    query: "",
    searchAccountId: "",
    searchFolderId: "",
    searchDateRange: null,
    toMeOnly: false,
    hasFilesOnly: false,
    attachmentKind: "",
    recipientFilter: null,
    senderFilter: "",
    selectedIds: [],
    selectionAnchor: "",
    listOffset: 0,
    listCursors: [],
    listFilterError: false,
    listSort: { sortBy: "date", sortDirection: "desc" },
    emails: [],
    prefs: {},
  };

  const sandbox = {
    document: doc,
    window: {},
    $: (id) => doc.getElementById(id),
    LOCAL_ACCOUNT_ID: "__local__",
    state,
    selectedFolderNode: () => ({ id: "inbox", name: "Inbox" }),
    selectedAccount: () => ({ id: "acc1", email: "user@example.com" }),
    aggregateMailView: () => "",
    activeRecipientFilter: () => state.recipientFilter,
    activeSenderFilter: () => state.senderFilter,
    clearListFilterInput: () => {},
    clearSearchDateRange: () => {},
    applySearch: async () => {},
    openConnectFor: () => {},
    redactDebugText: (t) => String(t || ""),
    outboxEmptyCopy: () => "Outbox empty.",
    allAccountMailEmptyCopy: () => "All inbox empty.",
    selectAggregateMail: () => {},
    refresh: () => {},
    currentFolderSync: () => null,
    guard: (fn) => Promise.resolve().then(fn),
    loadList: async (fromNetwork, offset, options) => {
      loadListCalls.push({
        fromNetwork,
        offset,
        options,
        hasFilesOnly: state.hasFilesOnly,
        attachmentKind: state.attachmentKind,
        query: state.query,
      });
    },
    renderList: () => { renderListCalls.push(true); },
    foldersOf: () => [],
    morrowPrimaryMailboxes: null,
    senderName: (from) => String(from || ""),
    senderInitial: () => "A",
    avatarColor: () => "#193c34",
    shownWhen: () => "Today",
    mailListDateText: () => "10:00",
    mailRecipientText: () => "bob@example.com",
    mailReplyForwardCell: () => doc.createElement("span"),
    mailAttachmentPrefix: () => {
      const s = doc.createElement("span");
      s.className = "mail-attachment-prefix";
      return s;
    },
    accountLabel: (m) => m.email || "Account",
    visibleMailColumns: () => ["sender", "subject", "date"],
    rowAction: (action, label) => {
      const b = doc.createElement("button");
      b.setAttribute("data-action", action);
      b.textContent = label;
      return b;
    },
    rowCheck: () => doc.createElement("input"),
    starIcon: () => doc.createElement("span"),
    toggleStar: () => {},
    replyFromList: () => {},
    isLocalMail: (email) => email.accountId === "__local__",
    paintRowStar: () => {},
    syncRowOpeningState: () => false,
    ensureMailListDelegation: () => null,
    readerCurrentId: () => "",
    pendingOpenId: "",
  };

  const snippet = [
    extractConstBlock(appSource, "ATTACHMENT_KIND_FILTERS"),
    extractFunction(appSource, "normalizeAttachmentKind"),
    extractFunction(appSource, "matchedAttachmentSummary"),
    extractFunction(appSource, "searchPreviewLine"),
    extractFunction(appSource, "filteredEmails"),
    extractFunction(appSource, "mailListRequest"),
    extractFunction(appSource, "hasFilesAvailable"),
    extractFunction(appSource, "ensureAttachmentKindChips"),
    extractFunction(appSource, "toggleHasFilesFilter"),
    extractFunction(appSource, "setAttachmentKindFilter"),
    extractFunction(appSource, "paintToMeFilter"),
    extractFunction(appSource, "createMailListEmptyState"),
    extractFunction(appSource, "clearMailListFilters"),
    extractFunction(appSource, "buildMailListEmptyState"),
    extractFunction(appSource, "currentMailListScope"),
    extractFunction(appSource, "messageRow"),
    "({ ATTACHMENT_KIND_FILTERS, normalizeAttachmentKind, matchedAttachmentSummary, searchPreviewLine, filteredEmails, mailListRequest, hasFilesAvailable, ensureAttachmentKindChips, toggleHasFilesFilter, setAttachmentKindFilter, paintToMeFilter, clearMailListFilters, buildMailListEmptyState, currentMailListScope, messageRow })",
  ].join("\n\n");

  const api = vm.runInNewContext(snippet, sandbox);

  // 1. Attachment filename search preview + XSS-safe badge rendering
  state.query = "booking-88412";
  const attSearchEmail = {
    id: "m1",
    accountId: "acc1",
    folderId: "inbox",
    from: "hotel@example.com",
    subject: "Fwd: Saturday",
    snippet: "Attached!",
    date: "2026-12-22T10:00:00Z",
    hasAttachments: true,
    matchedAttachments: ["booking-88412.pdf"],
    searchPreview: { field: "attachment", text: "booking-88412.pdf" },
  };
  assert.equal(api.searchPreviewLine(attSearchEmail), "Attachment: booking-88412.pdf");
  assert.equal(api.matchedAttachmentSummary(attSearchEmail), "booking-88412.pdf");

  const row1 = api.messageRow(attSearchEmail, { id: "acc1", email: "user@example.com" });
  const badge1 = row1.querySelector(".mail-attachment-match");
  assert.ok(badge1, "expected .mail-attachment-match badge in messageRow");
  assert.equal(badge1.textContent, "Attachment: booking-88412.pdf");
  assert.equal(badge1.innerHTMLWriteCount, 0);

  // Local Folders search result (without searchPreview, only matchedAttachments) + XSS payload
  const xssFilename = "<img src=x onerror=alert(1)>.pdf";
  const localFolderEmail = {
    id: "m2",
    accountId: "__local__",
    folderId: "lf-1",
    from: "club@example.com",
    subject: "Re: Updates",
    snippet: "See attached",
    date: "2026-12-22T11:00:00Z",
    hasAttachments: true,
    matchedAttachments: [xssFilename, "schedule-v3.csv", "extra.zip"],
  };
  const row2 = api.messageRow(localFolderEmail, { id: "__local__", email: "Local Folders" });
  const badge2 = row2.querySelector(".mail-attachment-match");
  assert.ok(badge2, "expected .mail-attachment-match badge for Local Folders hit");
  assert.equal(badge2.textContent, `Attachment: ${xssFilename}, schedule-v3.csv (+1)`);
  assert.equal(badge2.children.length, 0, "XSS payload must stay plain text with zero child elements");

  // 1b. filteredEmails() standalone regression for attachment filename & attachment searchPreview
  const filteredEmailsSrc = extractFunction(appSource, "filteredEmails");
  assert.ok(!filteredEmailsSrc.includes("mail:search"), "filteredEmails must not reference mail:search");
  assert.ok(!filteredEmailsSrc.includes("textBody"), "filteredEmails must not reference textBody");
  const standaloneFilteredEmails = vm.runInNewContext(`(${filteredEmailsSrc})`, {});
  const attFilterRows = [
    { id: "m-att-only", subject: "Weekly notes", from: "alice@example.com", snippet: "See file", matchedAttachments: ["Q4-Invoice-2026.pdf"] },
    { id: "m-preview-only", subject: "Hotel", from: "desk@example.com", snippet: "Confirmed", searchPreview: { field: "attachment", text: "booking-88412.pdf" } },
    { id: "m-non-att-preview", subject: "Hotel", from: "desk@example.com", snippet: "Confirmed", searchPreview: { field: "body", text: "booking-88412.pdf" } },
    { id: "m-miss", subject: "Other", from: "bob@example.com", snippet: "Nothing here", matchedAttachments: ["readme.txt"] },
  ];
  assert.deepEqual(
    standaloneFilteredEmails(attFilterRows, "invoice").map((r) => r.id),
    ["m-att-only"],
    "filteredEmails must retain rows matching matchedAttachments case-insensitively"
  );
  assert.deepEqual(
    standaloneFilteredEmails(attFilterRows, "88412").map((r) => r.id),
    ["m-preview-only"],
    "filteredEmails must retain rows matching attachment searchPreview only"
  );

  // 2. Has files chips visibility, aria-pressed, and attachmentKind IPC params
  state.query = "";
  state.hasFilesOnly = false;
  state.attachmentKind = "";
  api.paintToMeFilter();
  const chipsGroup = doc.getElementById("list-attachment-kinds");
  assert.ok(chipsGroup, "expected #list-attachment-kinds container");
  assert.equal(chipsGroup.hidden, true, "chips must be hidden when Has files is off");

  await api.toggleHasFilesFilter();
  assert.equal(state.hasFilesOnly, true);
  assert.equal(state.attachmentKind, "");
  api.paintToMeFilter();
  assert.equal(chipsGroup.hidden, false, "chips must be visible when Has files is on");

  const chipButtons = chipsGroup.querySelectorAll("button.attachment-kind-chip");
  const expectedKinds = ["", "pdf", "spreadsheets", "images", "zip", "documents"];
  assert.deepEqual(
    chipButtons.map((b) => b.dataset.attachmentKind),
    expectedKinds,
    "expected All files + 5 backend attachmentKind chips"
  );
  assert.equal(chipButtons[0].getAttribute("aria-pressed"), "true");

  // Click PDF chip
  chipButtons[1].click();
  await new Promise((r) => setImmediate(r));
  assert.equal(state.attachmentKind, "pdf");
  api.paintToMeFilter();
  assert.equal(chipButtons[1].getAttribute("aria-pressed"), "true");
  assert.equal(chipButtons[0].getAttribute("aria-pressed"), "false");

  const listReq = api.mailListRequest({
    accountId: "acc1",
    folderId: "inbox",
    hasFilesOnly: state.hasFilesOnly,
    attachmentKind: state.attachmentKind,
  });
  assert.equal(listReq.channel, "mail:listFromCache");
  assert.equal(listReq.params.filterAttachments, true);
  assert.equal(listReq.params.attachmentKind, "pdf");

  // Search mode also passes filterAttachments + attachmentKind
  state.query = "invoice";
  assert.equal(api.hasFilesAvailable(), true, "Has files must be available in local search");
  const searchReq = api.mailListRequest(state, true);
  assert.equal(searchReq.channel, "mail:searchLocal");
  assert.equal(searchReq.params.filterAttachments, true);
  assert.equal(searchReq.params.attachmentKind, "pdf");

  const scopePdf = api.currentMailListScope();
  await api.setAttachmentKindFilter("spreadsheets");
  assert.equal(state.attachmentKind, "spreadsheets");
  assert.notEqual(api.currentMailListScope(), scopePdf, "currentMailListScope must reflect attachmentKind");

  // 3. Resetting attachmentKind on toggle off & Clear filter (including empty-state Clear filter)
  await api.toggleHasFilesFilter();
  assert.equal(state.hasFilesOnly, false);
  assert.equal(state.attachmentKind, "", "toggling Has files off must reset attachmentKind");

  // Re-enable and test empty-state Clear filter
  state.query = "";
  state.hasFilesOnly = true;
  state.attachmentKind = "zip";
  const emptyEl = api.buildMailListEmptyState({ listQuery: "", folder: { id: "inbox" }, account: { id: "acc1" } });
  const clearBtn = emptyEl.querySelectorAll("button").find((b) => b.textContent === "Clear filter");
  assert.ok(clearBtn, "expected Clear filter button in empty state");
  const beforeLoads = loadListCalls.length;
  clearBtn.click();
  await new Promise((r) => setImmediate(r));
  assert.equal(state.hasFilesOnly, false);
  assert.equal(state.attachmentKind, "", "Clear filter must reset attachmentKind");
  assert.ok(loadListCalls.length > beforeLoads, "Clear filter must reload list");

  // Search mode + Has files -> Clear filter must reload search
  state.query = "invoice";
  state.hasFilesOnly = true;
  state.attachmentKind = "documents";
  const beforeSearchClear = loadListCalls.length;
  await api.clearMailListFilters();
  assert.equal(state.hasFilesOnly, false);
  assert.equal(state.attachmentKind, "");
  assert.equal(loadListCalls.length, beforeSearchClear + 1, "Clear filter in search mode with Has files must reload");

  // 4. CSS A11y & hit target checks
  assert.match(appCss, /\.attachment-kind-chips\b/, "expected .attachment-kind-chips in renderer/app.css");
  assert.match(appCss, /\.attachment-kind-chip\b[\s\S]*?min-width:\s*24px/, "expected >=24px min-width on attachment kind chips");
  assert.match(appCss, /\.attachment-kind-chip\b[\s\S]*?min-height:\s*24px/, "expected >=24px min-height on attachment kind chips");
  assert.match(appCss, /\.attachment-kind-chip:focus-visible/, "expected :focus-visible style on attachment kind chips");
  assert.match(appCss, /\.mail-attachment-match\b/, "expected .mail-attachment-match in renderer/app.css");
  assert.match(
    appCss,
    /#messages\s+#message-list\s+\.mail-attachment-match\s*\{[^}]*grid-column:\s*1\s*\/\s*-1;[^}]*justify-self:\s*start;/,
    "expected #messages #message-list .mail-attachment-match to span full grid width with justify-self: start"
  );

  // 5. Features ADR sync checks
  const expectedFeatures = readExpectedFeatures();
  assert.ok(expectedFeatures.length > 0, "readExpectedFeatures must validate all expected manifests");
  for (const name of ["038-local-search.json", "900-local-mail-filters.json"]) {
    const rendererJson = JSON.parse(fs.readFileSync(path.join(root, "renderer/features", name), "utf8"));
    const expectedJson = JSON.parse(fs.readFileSync(path.join(root, "scripts/check-boot-path/features", name), "utf8"));
    assert.deepEqual(
      expectedJson,
      [rendererJson.id, rendererJson.title, rendererJson.category, rendererJson.blurb],
      `${name} tuple in scripts/check-boot-path/features must match renderer/features`
    );
    if (name === "038-local-search.json") {
      assert.match(rendererJson.blurb, /attachment filename/i, "038-local-search.json must document attachment filename search");
      assert.match(rendererJson.blurb, /Attachment:/, "038-local-search.json must mention Attachment: label");
    }
    if (name === "900-local-mail-filters.json") {
      assert.match(rendererJson.blurb, /Has files/, "900-local-mail-filters.json must mention Has files");
      for (const kindLabel of ["PDF", "Spreadsheets", "Images", "ZIP", "Documents"]) {
        assert.match(rendererJson.blurb, new RegExp(kindLabel), `900-local-mail-filters.json must mention ${kindLabel}`);
      }
    }
  }

  console.log("PASS check-attachment-search-and-type-filter");
}

runTests().catch((err) => {
  console.error(err);
  process.exit(1);
});
