"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const rootDir = path.join(__dirname, "..");
const appJsPath = path.join(rootDir, "renderer", "app.js");
const appCssPath = path.join(rootDir, "renderer", "app.css");
const rendererFeaturePath = path.join(rootDir, "renderer", "features", "900-contact-latest-mail.json");
const bootFeaturePath = path.join(rootDir, "scripts", "check-boot-path", "features", "900-contact-latest-mail.json");

function readLf(filePath) {
  return fs.readFileSync(filePath, "utf8").replace(/\r?\n/g, "\n");
}

function extractSenderHistoryBlock(appSource) {
  const start = appSource.indexOf("let senderHistoryGen = 0;");
  const end = appSource.indexOf("const RECIPIENT_SUGGEST_CACHE_MAX = 64;");
  assert.ok(start >= 0 && end > start, "senderHistory block must exist in renderer/app.js");
  return appSource.slice(start, end);
}

function createFakeDom() {
  const byId = new Map();

  class FakeClassList {
    constructor(el) {
      this._el = el;
      this._set = new Set();
    }
    _syncFromString(str) {
      this._set = new Set(String(str || "").split(/\s+/).filter(Boolean));
    }
    _toString() {
      return Array.from(this._set).join(" ");
    }
    add(...names) {
      for (const n of names) if (n) this._set.add(n);
      this._el._className = this._toString();
    }
    remove(...names) {
      for (const n of names) this._set.delete(n);
      this._el._className = this._toString();
    }
    toggle(name, force) {
      const shouldAdd = force === undefined ? !this._set.has(name) : !!force;
      if (shouldAdd) this._set.add(name);
      else this._set.delete(name);
      this._el._className = this._toString();
      return shouldAdd;
    }
    contains(name) {
      return this._set.has(name);
    }
  }

  class FakeElement {
    constructor(tagName) {
      this.tagName = String(tagName || "div").toUpperCase();
      this._id = "";
      this._className = "";
      this.classList = new FakeClassList(this);
      this.children = [];
      this.parentNode = null;
      this.attributes = new Map();
      this.dataset = {};
      this.listeners = new Map();
      this.textContent = "";
      this.hidden = false;
      this.disabled = false;
      this.open = false;
      this.type = "";
      this.value = "";
      this.selected = false;
      this.focused = false;
    }
    get id() { return this._id; }
    set id(val) {
      if (this._id && byId.get(this._id) === this) byId.delete(this._id);
      this._id = String(val || "");
      if (this._id) byId.set(this._id, this);
    }
    get className() { return this._className; }
    set className(val) {
      this._className = String(val || "");
      this.classList._syncFromString(this._className);
    }
    get nextSibling() {
      if (!this.parentNode) return null;
      const idx = this.parentNode.children.indexOf(this);
      return idx >= 0 && idx + 1 < this.parentNode.children.length ? this.parentNode.children[idx + 1] : null;
    }
    setAttribute(name, value) {
      this.attributes.set(String(name), String(value));
    }
    getAttribute(name) {
      return this.attributes.has(String(name)) ? this.attributes.get(String(name)) : null;
    }
    appendChild(child) {
      if (!child) return child;
      if (child.parentNode) child.parentNode.removeChild(child);
      child.parentNode = this;
      this.children.push(child);
      if (child.tagName === "OPTION" && this.tagName === "SELECT") {
        const options = this.children.filter((node) => node.tagName === "OPTION");
        if (child.selected || (options.length === 1 && !options.some((opt) => opt.selected))) {
          this.value = child.value;
        }
      }
      return child;
    }
    append(...nodes) {
      for (const node of nodes) this.appendChild(node);
    }
    removeChild(child) {
      const idx = this.children.indexOf(child);
      if (idx >= 0) {
        this.children.splice(idx, 1);
        child.parentNode = null;
      }
      return child;
    }
    insertBefore(newNode, refNode) {
      if (!refNode) return this.appendChild(newNode);
      if (newNode.parentNode) newNode.parentNode.removeChild(newNode);
      const idx = this.children.indexOf(refNode);
      newNode.parentNode = this;
      if (idx < 0) this.children.push(newNode);
      else this.children.splice(idx, 0, newNode);
      return newNode;
    }
    replaceChildren(...nodes) {
      for (const c of this.children) c.parentNode = null;
      this.children = [];
      for (const n of nodes) this.appendChild(n);
    }
    addEventListener(type, fn) {
      if (!this.listeners.has(type)) this.listeners.set(type, []);
      this.listeners.get(type).push(fn);
    }
    dispatchEvent(type, event = {}) {
      const list = this.listeners.get(type) || [];
      for (const fn of list) fn({ target: this, ...event });
    }
    click() {
      this.dispatchEvent("click");
    }
    focus() {
      this.focused = true;
    }
    querySelector(selector) {
      if (selector === ":scope > .body-pending") {
        return this.children.find((c) => c.classList.contains("body-pending")) || null;
      }
      return this.querySelectorAll(selector)[0] || null;
    }
    querySelectorAll(selector) {
      const out = [];
      const walk = (node) => {
        for (const child of node.children) {
          if (matchesSelector(child, selector)) out.push(child);
          walk(child);
        }
      };
      walk(this);
      return out;
    }
    get allText() {
      const parts = [];
      if (this.textContent) parts.push(this.textContent);
      for (const child of this.children) parts.push(child.allText);
      return parts.filter(Boolean).join(" ");
    }
  }

  function matchesSelector(el, selector) {
    if (selector.startsWith("#")) return el.id === selector.slice(1);
    if (selector.startsWith(".")) return el.classList.contains(selector.slice(1));
    const attrMatch = /^\[([a-z0-9-]+)="([^"]+)"\]$/i.exec(selector);
    if (attrMatch) {
      const [, attr, val] = attrMatch;
      if (attr === "data-latest-direction") return el.dataset.latestDirection === val;
      return el.getAttribute(attr) === val;
    }
    return el.tagName === selector.toUpperCase();
  }

  const document = {
    createElement: (tag) => new FakeElement(tag),
    createTextNode: (text) => {
      const n = new FakeElement("#text");
      n.textContent = String(text);
      return n;
    },
    getElementById: (id) => byId.get(id) || null,
  };

  const dialog = document.createElement("dialog");
  dialog.id = "sender-history";
  const dialogBody = document.createElement("div");
  dialogBody.className = "dialog-body";
  const title = document.createElement("h2");
  title.id = "sender-history-title";
  const desc = document.createElement("p");
  desc.id = "sender-history-desc";
  const chips = document.createElement("div");
  chips.id = "sender-history-chips";
  const body = document.createElement("div");
  body.id = "sender-history-body";
  const more = document.createElement("button");
  more.id = "sender-history-more";
  more.hidden = true;
  dialogBody.append(title, desc, chips, body, more);
  dialog.appendChild(dialogBody);

  return { document, dialog, dialogBody, title, desc, chips, body, more, $: (id) => byId.get(id) || null };
}

function loadHarness(options = {}) {
  const dom = createFakeDom();
  const calls = [];
  const openedReaders = [];
  const statuses = [];
  const eventHandlers = new Map();
  let readerWindow = !!options.isReaderWindow;

  const state = {
    accountId: options.accountId ?? "acct-work",
    allInbox: !!options.allInbox,
    outbox: !!options.outbox,
    email: options.email || { id: "cur-1", accountId: "acct-work", messageId: "<cur-1@work.test>" },
    accounts: options.accounts || [
      { id: "acct-work", email: "work@example.com", label: "Work" },
      { id: "acct-personal", email: "me@personal.test", label: "Personal" },
    ],
  };

  const api = {
    openReaderWindow: options.openReaderWindow || (async (seed) => {
      openedReaders.push(seed);
    }),
    on: (channel, handler) => {
      eventHandlers.set(channel, handler);
    },
  };

  const context = {
    document: dom.document,
    window: {},
    $: dom.$,
    state,
    api,
    LOCAL_ACCOUNT_ID: "__morrow_local__",
    isReaderWindow: () => readerWindow,
    setReaderWindow: (v) => { readerWindow = !!v; },
    shownWhen: (date) => (date && !Number.isNaN(date.getTime()) ? date.toISOString().slice(0, 10) : ""),
    accountLabel: (acct) => {
      const email = (acct && (acct.email || acct.displayEmail)) || "";
      const name = String((acct && (acct.label || acct.name)) || "").trim();
      if (name && email && name !== email) return `${name} · ${email}`;
      return email || name || (acct && acct.id) || "";
    },
    showStatus: (msg, isErr) => { statuses.push({ msg, isErr: !!isErr }); },
    openDialog: (id) => {
      const el = dom.$(id);
      if (el) el.open = true;
    },
    closeDialog: (id) => {
      const el = dom.$(id);
      if (el) el.open = false;
    },
    createCenterLoader: (text) => {
      const el = dom.document.createElement("div");
      el.className = "body-pending";
      el.textContent = text;
      return el;
    },
    motionApi: () => null,
    loadReaderWindowSeed: async () => {},
    call: async (channel, payload) => {
      calls.push({ channel, payload: structuredClone(payload) });
      if (typeof options.onCall === "function") return options.onCall(channel, payload);
      return { rows: [], accounts: [], exhausted: true, mailboxLatest: null };
    },
  };

  const block = extractSenderHistoryBlock(readLf(appJsPath));
  vm.createContext(context);
  vm.runInContext(
    `${block}\nthis.__exports = { openSenderHistory, switchSenderLatestScope, openContactLatestRow, openSenderReader, wireSenderHistory, paintSenderHistory, getView: () => senderHistoryView };`,
    context,
  );
  context.__exports.wireSenderHistory();

  return { dom, calls, openedReaders, statuses, eventHandlers, state, exports: context.__exports, setReaderWindow: context.setReaderWindow };
}

test("W4-FE-3 static hygiene: 0 innerHTML, 0 inline .style, no remote/AI search, CRLF-safe, symmetric Features ADR", () => {
  const appSource = readLf(appJsPath);
  const cssSource = readLf(appCssPath);
  const block = extractSenderHistoryBlock(appSource);

  assert.strictEqual(block.includes("innerHTML"), false, "senderHistory block must not use innerHTML");
  assert.strictEqual(block.includes("outerHTML"), false, "senderHistory block must not use outerHTML");
  assert.strictEqual(block.includes("insertAdjacentHTML"), false, "senderHistory block must not use insertAdjacentHTML");
  assert.strictEqual(/\.\s*style\s*[.=]/.test(block), false, "senderHistory block must not assign element.style");
  assert.strictEqual(/openSenderReader\s*\(\s*row\s*,\s*(?:\/\*[^*]*\*\/\s*)?true\s*\)/.test(block), true, "latest card click must call openSenderReader(row, true)");
  assert.strictEqual(block.includes("ai:"), false, "must not invoke AI summary IPC");
  assert.strictEqual(block.includes("searchRemote"), false, "must not invoke remote search IPC");
  assert.ok(cssSource.includes(".sender-history-latest"), "app.css must style .sender-history-latest");
  assert.ok(cssSource.includes("forced-colors: active"), "app.css must include forced-colors support");

  const rendererFeature = JSON.parse(readLf(rendererFeaturePath));
  const bootFeature = JSON.parse(readLf(bootFeaturePath));
  assert.deepStrictEqual(
    [rendererFeature.id, rendererFeature.title, rendererFeature.category, rendererFeature.blurb],
    bootFeature,
    "renderer/features and scripts/check-boot-path/features manifests must match",
  );
  assert.strictEqual(rendererFeature.id, "contact-latest-mail");
});

test("W4-FE-3 renders Latest downloaded in <Mailbox> with Last received & Last sent and opens with keepUnread=true", async () => {
  const harness = loadHarness({
    onCall: async (channel, payload) => {
      assert.strictEqual(channel, "mail:searchSender");
      assert.strictEqual(payload.selectedAccountId, "acct-work");
      return {
        accounts: [
          { accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" },
          { accountId: "acct-personal", email: "me@personal.test", label: "Personal", status: "ok" },
        ],
        rows: [
          { id: "in-1", accountId: "acct-work", subject: "Building repair reply", date: "2026-12-20T09:00:00Z", unread: true },
        ],
        exhausted: true,
        mailboxLatest: {
          accountId: "acct-work",
          scope: "downloaded",
          incoming: { id: "in-1", accountId: "acct-work", subject: "Building repair reply", date: "2026-12-20T09:00:00Z", unread: true },
          sent: { id: "sent-1", accountId: "acct-work", subject: "Requested elevator schedule", date: "2026-12-19T15:30:00Z", unread: false },
        },
      };
    },
  });

  await harness.exports.openSenderHistory("manager@building.test");
  const latestSection = harness.dom.$("sender-history-latest");
  assert.ok(latestSection, "#sender-history-latest must be inserted above #sender-history-body");
  assert.strictEqual(latestSection.nextSibling, harness.dom.body, "summary card must appear immediately above #sender-history-body");

  const title = latestSection.querySelector(".sender-history-latest-title");
  assert.strictEqual(title.textContent, "Latest downloaded in Work · work@example.com");

  const incomingBtn = latestSection.querySelector('[data-latest-direction="incoming"]');
  const sentBtn = latestSection.querySelector('[data-latest-direction="sent"]');
  assert.strictEqual(incomingBtn.tagName, "BUTTON");
  assert.strictEqual(sentBtn.tagName, "BUTTON");
  assert.ok(incomingBtn.allText.includes("Last received"));
  assert.ok(incomingBtn.allText.includes("2026-12-20"));
  assert.ok(incomingBtn.allText.includes("Building repair reply"));
  assert.ok(sentBtn.allText.includes("Last sent"));
  assert.ok(sentBtn.allText.includes("2026-12-19"));
  assert.ok(sentBtn.allText.includes("Requested elevator schedule"));

  incomingBtn.click();
  sentBtn.click();
  await Promise.resolve();
  assert.deepStrictEqual(JSON.parse(JSON.stringify(harness.openedReaders)), [
    { accountId: "acct-work", messageId: "in-1", keepUnread: true },
    { accountId: "acct-work", messageId: "sent-1", keepUnread: true },
  ]);
});

test("W4-FE-3 renders explicit empty states for missing incoming or sent direction", async () => {
  const harness = loadHarness({
    onCall: async () => ({
      accounts: [{ accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" }],
      rows: [],
      exhausted: true,
      mailboxLatest: {
        accountId: "acct-work",
        scope: "downloaded",
        incoming: null,
        sent: { id: "sent-9", accountId: "acct-work", subject: "Proposed lesson date", date: "2026-12-18T11:00:00Z", unread: false },
      },
    }),
  });

  await harness.exports.openSenderHistory("tutor@music.test");
  let section = harness.dom.$("sender-history-latest");
  let incoming = section.querySelector('[data-latest-direction="incoming"]');
  let sent = section.querySelector('[data-latest-direction="sent"]');
  assert.strictEqual(incoming.tagName, "DIV");
  assert.ok(incoming.allText.includes("No downloaded incoming mail"));
  assert.strictEqual(sent.tagName, "BUTTON");
  assert.ok(sent.allText.includes("Proposed lesson date"));

  // Now verify missing sent direction
  const harness2 = loadHarness({
    onCall: async () => ({
      accounts: [{ accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" }],
      rows: [],
      exhausted: true,
      mailboxLatest: {
        accountId: "acct-work",
        scope: "downloaded",
        incoming: { id: "in-9", accountId: "acct-work", subject: "Lesson confirmed", date: "2026-12-19T12:00:00Z", unread: false },
        sent: null,
      },
    }),
  });

  await harness2.exports.openSenderHistory("tutor@music.test");
  section = harness2.dom.$("sender-history-latest");
  incoming = section.querySelector('[data-latest-direction="incoming"]');
  sent = section.querySelector('[data-latest-direction="sent"]');
  assert.strictEqual(incoming.tagName, "BUTTON");
  assert.strictEqual(sent.tagName, "DIV");
  assert.ok(sent.allText.includes("No downloaded sent mail"));
});

test("W4-FE-3 switches mailbox scope cleanly with clear scope notice and stays isolated from Window::Reader", async () => {
  const harness = loadHarness({
    onCall: async (_channel, payload) => ({
      accounts: [
        { accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" },
        { accountId: "acct-personal", email: "me@personal.test", label: "Personal", status: "ok" },
      ],
      rows: [],
      exhausted: true,
      mailboxLatest: {
        accountId: payload.selectedAccountId,
        scope: "downloaded",
        incoming: payload.selectedAccountId === "acct-personal"
          ? { id: "p-in", accountId: "acct-personal", subject: "Personal thread", date: "2026-12-21T08:00:00Z", unread: false }
          : null,
        sent: null,
      },
    }),
  });

  await harness.exports.openSenderHistory("contact@example.com");
  await harness.exports.switchSenderLatestScope("acct-personal");

  assert.strictEqual(harness.calls.length, 2);
  assert.strictEqual(harness.calls[1].payload.selectedAccountId, "acct-personal");
  const section = harness.dom.$("sender-history-latest");
  assert.strictEqual(section.querySelector(".sender-history-latest-title").textContent, "Latest downloaded in Personal · me@personal.test");
  assert.ok(section.querySelector(".sender-history-latest-scope-note").textContent.includes("Scope switched to Personal · me@personal.test"));
  assert.ok(section.querySelector('[data-latest-direction="incoming"]').allText.includes("Personal thread"));

  // Window::Reader isolation: no calls and no rendering when in reader window
  const readerHarness = loadHarness({ isReaderWindow: true });
  await readerHarness.exports.openSenderHistory("contact@example.com");
  assert.strictEqual(readerHarness.calls.length, 0);
  assert.strictEqual(readerHarness.dom.$("sender-history-latest"), null);
});

test("W4-FE-3 shows inline status notice when local message source is unavailable or reader:openFailed fires", async () => {
  const harness = loadHarness({
    openReaderWindow: async () => {
      throw new Error("Cached message file missing");
    },
    onCall: async () => ({
      accounts: [{ accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" }],
      rows: [],
      exhausted: true,
      mailboxLatest: {
        accountId: "acct-work",
        scope: "downloaded",
        incoming: { id: "in-bad", accountId: "acct-work", subject: "Missing local copy", date: "2026-12-20T09:00:00Z", unread: true },
        sent: null,
      },
    }),
  });

  await harness.exports.openSenderHistory("manager@building.test");
  const incomingBtn = harness.dom.$("sender-history-latest").querySelector('[data-latest-direction="incoming"]');
  incomingBtn.click();
  await new Promise((resolve) => setTimeout(resolve, 0));

  const statusNode = harness.dom.$("sender-history-latest-status");
  assert.strictEqual(statusNode.hidden, false);
  assert.ok(statusNode.textContent.includes("Cached message file missing"));
  assert.strictEqual(statusNode.classList.contains("is-error"), true);

  // Also verify missing local row source guard
  await harness.exports.openContactLatestRow({ id: "", accountId: "acct-work" });
  assert.strictEqual(statusNode.textContent, "Local message source is unavailable.");
  assert.strictEqual(statusNode.hidden, false);

  // Also test async reader:openFailed event
  const openFailed = harness.eventHandlers.get("reader:openFailed");
  assert.strictEqual(typeof openFailed, "function");
  openFailed({ message: "Local source could not be opened." });
  assert.strictEqual(statusNode.textContent, "Local source could not be opened.");
  assert.strictEqual(statusNode.hidden, false);
});

test("W4-FE-3 skips LOCAL_ACCOUNT_ID from Local Folders and shows placeholder option when selected scope is unmatched", async () => {
  // Case 1: Opened from Local Folders with a synced account available -> falls back to first non-local synced account
  const fallbackHarness = loadHarness({
    accountId: "__morrow_local__",
    email: { id: "local-1", accountId: "__morrow_local__", messageId: "<local-1@local>" },
    accounts: [
      { id: "__morrow_local__", label: "Local Folders", isLocal: true },
      { id: "acct-work", email: "work@example.com", label: "Work" },
      { id: "acct-personal", email: "me@personal.test", label: "Personal" },
    ],
    onCall: async (_channel, payload) => ({
      accounts: [
        { accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" },
        { accountId: "acct-personal", email: "me@personal.test", label: "Personal", status: "ok" },
      ],
      rows: [],
      exhausted: true,
      mailboxLatest: {
        accountId: payload.selectedAccountId,
        scope: "downloaded",
        incoming: null,
        sent: null,
      },
    }),
  });

  await fallbackHarness.exports.openSenderHistory("contact@example.com");
  assert.strictEqual(fallbackHarness.calls.length, 1);
  assert.strictEqual(fallbackHarness.calls[0].payload.selectedAccountId, "acct-work");
  assert.strictEqual(fallbackHarness.calls[0].payload.preferAccountId, "");
  const fallbackTitle = fallbackHarness.dom.$("sender-history-latest").querySelector(".sender-history-latest-title").textContent;
  assert.strictEqual(fallbackTitle.includes("__morrow_local__"), false);
  assert.strictEqual(fallbackTitle, "Latest downloaded in Work · work@example.com");

  // Case 2: Opened from Local Folders with no local state synced accounts, then backend returns 1 synced account
  // selectedAccountId is "" (unmatched) -> <select> renders with disabled selected placeholder so choosing the first synced mailbox fires change
  const unmatchedHarness = loadHarness({
    accountId: "__morrow_local__",
    email: { id: "local-2", accountId: "__morrow_local__", messageId: "<local-2@local>" },
    accounts: [
      { id: "__morrow_local__", label: "Local Folders", isLocal: true },
    ],
    onCall: async (_channel, payload) => {
      if (!payload.selectedAccountId) {
        return {
          accounts: [
            { accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" },
          ],
          rows: [],
          exhausted: true,
          mailboxLatest: null,
        };
      }
      return {
        accounts: [
          { accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" },
        ],
        rows: [],
        exhausted: true,
        mailboxLatest: {
          accountId: payload.selectedAccountId,
          scope: "downloaded",
          incoming: { id: "in-10", accountId: "acct-work", subject: "Synced after pick", date: "2026-12-22T09:00:00Z", unread: false },
          sent: null,
        },
      };
    },
  });

  await unmatchedHarness.exports.openSenderHistory("contact@example.com");
  assert.strictEqual(unmatchedHarness.calls[0].payload.selectedAccountId, "");
  let section = unmatchedHarness.dom.$("sender-history-latest");
  assert.strictEqual(section.querySelector(".sender-history-latest-title").textContent, "Latest downloaded in selected mailbox");
  const select = section.querySelector(".sender-history-latest-select");
  assert.ok(select, "<select> must be rendered when scopeAccounts.length > 0 and accountId is unmatched");
  assert.strictEqual(select.children.length, 2);
  assert.strictEqual(select.children[0].value, "");
  assert.strictEqual(select.children[0].disabled, true);
  assert.strictEqual(select.children[0].selected, true);
  assert.strictEqual(select.children[0].textContent, "Select a mailbox…");
  assert.strictEqual(select.value, "", "initial <select> value must be placeholder empty string, not first synced account");

  // Picking the first synced mailbox changes value from "" to "acct-work" and triggers switchSenderLatestScope
  select.value = "acct-work";
  select.dispatchEvent("change");
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.strictEqual(unmatchedHarness.calls.length, 2);
  assert.strictEqual(unmatchedHarness.calls[1].payload.selectedAccountId, "acct-work");
  section = unmatchedHarness.dom.$("sender-history-latest");
  assert.ok(section.querySelector('[data-latest-direction="incoming"]').allText.includes("Synced after pick"));
});

test("W4-FE-3 shows unavailable state and inline error (no false-negative empty cards) when scope switch RPC fails", async () => {
  let callIndex = 0;
  const harness = loadHarness({
    onCall: async (_channel, payload) => {
      callIndex += 1;
      if (callIndex === 1) {
        return {
          accounts: [
            { accountId: "acct-work", email: "work@example.com", label: "Work", status: "ok" },
            { accountId: "acct-personal", email: "me@personal.test", label: "Personal", status: "ok" },
          ],
          rows: [
            { id: "in-1", accountId: "acct-work", subject: "Existing row", date: "2026-12-20T09:00:00Z", unread: false },
          ],
          exhausted: true,
          mailboxLatest: {
            accountId: payload.selectedAccountId,
            scope: "downloaded",
            incoming: { id: "in-1", accountId: "acct-work", subject: "Existing row", date: "2026-12-20T09:00:00Z", unread: false },
            sent: null,
          },
        };
      }
      throw new Error("Local index busy");
    },
  });

  await harness.exports.openSenderHistory("contact@example.com");
  await harness.exports.switchSenderLatestScope("acct-personal");

  const view = harness.exports.getView();
  assert.strictEqual(view.latestFailed, true);
  assert.strictEqual(view.rows.length, 1, "existing rows remain so view.failed stays false");
  assert.strictEqual(view.failed, false);

  const section = harness.dom.$("sender-history-latest");
  assert.strictEqual(section.querySelector('[data-latest-direction="incoming"]'), null, "must not render false-negative incoming empty card on RPC failure");
  assert.strictEqual(section.querySelector('[data-latest-direction="sent"]'), null, "must not render false-negative sent empty card on RPC failure");
  assert.strictEqual(section.allText.includes("No downloaded incoming mail"), false);
  assert.strictEqual(section.allText.includes("No downloaded sent mail"), false);
  assert.ok(section.allText.includes("Latest downloaded mail is unavailable."));

  const statusNode = harness.dom.$("sender-history-latest-status");
  assert.strictEqual(statusNode.hidden, false);
  assert.strictEqual(statusNode.textContent, "Local index busy");
  assert.strictEqual(statusNode.classList.contains("is-error"), true);
});
