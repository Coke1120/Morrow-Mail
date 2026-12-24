"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const ROOT = path.resolve(__dirname, "..");
const senderHistory = require("../shared/sender-history");

function createFakeDom(initialNow = 1_700_000_000_000) {
  let now = initialNow;
  let nextTimerId = 1;
  const timers = new Map();

  function FakeEvent(type) {
    this.type = type;
    this.defaultPrevented = false;
  }
  FakeEvent.prototype.preventDefault = function () {
    this.defaultPrevented = true;
  };
  class FakeFocusEvent extends FakeEvent {
    constructor(type = "focus") {
      super(type);
    }
  }

  class FakeElement {
    constructor(tagName) {
      this.tagName = String(tagName || "DIV").toUpperCase();
      this.id = "";
      this.className = "";
      this.textContent = "";
      this.hidden = false;
      this.disabled = false;
      this.open = false;
      this.type = "";
      this.value = "";
      this.checked = false;
      this.dataset = {};
      this.attributes = new Map();
      this.children = [];
      this.parentNode = null;
      this.listeners = new Map();
      this.isConnected = true;
    }
    setAttribute(name, value) {
      this.attributes.set(String(name), String(value));
    }
    getAttribute(name) {
      return this.attributes.has(String(name)) ? this.attributes.get(String(name)) : null;
    }
    appendChild(child) {
      if (child && typeof child === "object") {
        child.parentNode = this;
        this.children.push(child);
      }
      return child;
    }
    append(...nodes) {
      for (const node of nodes) this.appendChild(node);
    }
    after() {}
    replaceChildren(...nodes) {
      this.children = [];
      this.append(...nodes);
    }
    addEventListener(type, fn) {
      if (!this.listeners.has(type)) this.listeners.set(type, []);
      this.listeners.get(type).push(fn);
    }
    dispatchEvent(event) {
      const list = this.listeners.get(event.type) || [];
      for (const fn of list) fn(event);
      return !event.defaultPrevented;
    }
    click() {
      this.dispatchEvent(new FakeEvent("click"));
    }
    focus() {}
    closest() {
      return null;
    }
    contains() {
      return false;
    }
    querySelector() {
      return null;
    }
    querySelectorAll() {
      return [];
    }
    showModal() {
      this.open = true;
    }
    close() {
      this.open = false;
      this.dispatchEvent(new FakeEvent("close"));
    }
  }

  const windowListeners = new Map();
  const docListeners = new Map();
  const body = new FakeElement("body");
  const providerNodes = [new FakeElement("span"), new FakeElement("span")];
  for (const n of providerNodes) n.dataset.aiProvider = "1";

  const document = {
    body,
    hidden: false,
    activeElement: null,
    createElement(tag) {
      return new FakeElement(tag);
    },
    createTextNode(text) {
      return { nodeType: 3, textContent: String(text) };
    },
    getElementById() {
      return null;
    },
    querySelectorAll(selector) {
      if (selector === "[data-ai-provider]") return providerNodes;
      return [];
    },
    addEventListener(type, fn) {
      if (!docListeners.has(type)) docListeners.set(type, []);
      docListeners.get(type).push(fn);
    },
    dispatchEvent(event) {
      const list = docListeners.get(event.type) || [];
      for (const fn of list) fn(event);
    },
  };

  class FakeOption extends FakeElement {
    constructor(text, value) {
      super("option");
      this.textContent = String(text ?? "");
      this.value = String(value ?? "");
    }
  }

  class FakeDate extends Date {
    constructor(...args) {
      if (args.length === 0) super(now);
      else super(...args);
    }
    static now() {
      return now;
    }
  }

  function fakeSetTimeout(fn, delay = 0) {
    const id = nextTimerId++;
    timers.set(id, { fn, due: now + Math.max(0, Number(delay) || 0) });
    return id;
  }

  function fakeClearTimeout(id) {
    timers.delete(id);
  }

  function advanceTime(ms) {
    now += ms;
    while (true) {
      let nextEntry = null;
      for (const [id, entry] of timers.entries()) {
        if (entry.due <= now && (!nextEntry || entry.due < nextEntry.due)) {
          nextEntry = { id, ...entry };
        }
      }
      if (!nextEntry) break;
      timers.delete(nextEntry.id);
      nextEntry.fn();
    }
  }

  const window = {
    document,
    Date: FakeDate,
    Option: FakeOption,
    Event: FakeEvent,
    FocusEvent: FakeFocusEvent,
    setTimeout: fakeSetTimeout,
    clearTimeout: fakeClearTimeout,
    addEventListener(type, fn) {
      if (!windowListeners.has(type)) windowListeners.set(type, []);
      windowListeners.get(type).push(fn);
    },
    dispatchEvent(event) {
      const list = windowListeners.get(event.type) || [];
      for (const fn of list) fn(event);
    },
  };
  window.window = window;

  return {
    window,
    document,
    body,
    providerNodes,
    FakeEvent,
    FakeFocusEvent,
    advanceTime,
    setNow(value) {
      now = value;
    },
    get pendingTimerCount() {
      return timers.size;
    },
  };
}

function flushMicrotasks() {
  return new Promise((resolve) => setImmediate(resolve));
}

test("P1-4 sent-followup: FocusEvent never triggers semanticCheck:true and respects 15s cooldown", async () => {
  const env = createFakeDom(1_700_000_000_000);
  const src = fs.readFileSync(path.join(ROOT, "renderer/sent-followup.js"), "utf8").replace(/\r?\n/g, "\n");
  vm.runInNewContext(src, {
    window: env.window,
    document: env.document,
    Date: env.window.Date,
    Option: env.window.Option,
    setTimeout: env.window.setTimeout,
    clearTimeout: env.window.clearTimeout,
  });

  const calls = [];
  const call = async (channel, payload) => {
    calls.push({ channel, payload });
    if (payload.action === "overview") {
      return { sent: [], personal: [], history: [], accounts: [], settings: null, semanticStatus: null };
    }
    return { sent: [], personal: [] };
  };

  const api = env.window.morrowSentFollowups.create({ call, paintOriginal() {} });
  const host = env.document.createElement("div");
  env.body.appendChild(host);
  api.installList(host);
  await flushMicrotasks();

  assert.strictEqual(calls.length, 1);
  assert.strictEqual(calls[0].channel, "mail:sentFollowups");
  assert.strictEqual(calls[0].payload.action, "list");
  assert.notStrictEqual(calls[0].payload.checkSemantic, true);

  // Open Follow-ups dialog -> explicit semanticCheck: true
  host.children[0].click();
  await flushMicrotasks();
  assert.strictEqual(calls.length, 2);
  assert.deepStrictEqual({ ...calls[1].payload }, { action: "overview", semanticCheck: true });

  // Focus events within 15s passive cooldown must be suppressed (0 IPC calls)
  for (let i = 0; i < 5; i += 1) {
    env.window.dispatchEvent(new env.FakeFocusEvent("focus"));
  }
  await flushMicrotasks();
  assert.strictEqual(calls.length, 2, "Focus within 15s cooldown must not fire extra IPC");

  // After 15,000 ms cooldown, FocusEvent triggers refresh with semanticCheck: false (NEVER true)
  env.advanceTime(15_000);
  env.window.dispatchEvent(new env.FakeFocusEvent("focus"));
  await flushMicrotasks();
  assert.strictEqual(calls.length, 3);
  assert.deepStrictEqual({ ...calls[2].payload }, { action: "overview", semanticCheck: false });

  // Direct refresh(FocusEvent) also coerces strictly to checkSemantic === true -> false
  api.refresh(new env.FakeFocusEvent("focus"));
  env.advanceTime(250);
  await flushMicrotasks();
  assert.strictEqual(calls.length, 4);
  assert.deepStrictEqual({ ...calls[3].payload }, { action: "overview", semanticCheck: false });
});

test("P1-4 sent-followup: 10 rapid sync-driven refresh() calls coalesce into <=2 IPC calls via 250ms trailing debounce", async () => {
  const env = createFakeDom(1_700_000_000_000);
  const src = fs.readFileSync(path.join(ROOT, "renderer/sent-followup.js"), "utf8").replace(/\r?\n/g, "\n");
  vm.runInNewContext(src, {
    window: env.window,
    document: env.document,
    Date: env.window.Date,
    Option: env.window.Option,
    setTimeout: env.window.setTimeout,
    clearTimeout: env.window.clearTimeout,
  });

  const calls = [];
  const call = async (channel, payload) => {
    calls.push({ channel, payload });
    return { sent: [], personal: [] };
  };

  const api = env.window.morrowSentFollowups.create({ call, paintOriginal() {} });
  const host = env.document.createElement("div");
  env.body.appendChild(host);
  api.installList(host);
  await flushMicrotasks();

  const beforeBurst = calls.length;
  for (let i = 0; i < 10; i += 1) {
    api.refresh();
    env.advanceTime(20);
  }
  await flushMicrotasks();
  assert.strictEqual(calls.length - beforeBurst, 0, "Burst inside 250ms window must not fire immediately");

  env.advanceTime(250);
  await flushMicrotasks();
  const burstCalls = calls.length - beforeBurst;
  assert.ok(burstCalls >= 1 && burstCalls <= 2, `Expected 10 rapid sync events to coalesce into <=2 calls, got ${burstCalls}`);
  assert.strictEqual(calls[calls.length - 1].payload.action, "list");
  assert.notStrictEqual(calls[calls.length - 1].payload.checkSemantic, true);
});

test("P1-4 ai-provider-indicator: passive focus and visibilitychange share 15s cooldown", async () => {
  const env = createFakeDom(1_700_000_000_000);
  const calls = [];
  env.window.morrow = {
    invoke: async (channel) => {
      calls.push(channel);
      return { authMode: "chatgpt" };
    },
  };

  const src = fs.readFileSync(path.join(ROOT, "renderer/ai-provider-indicator.js"), "utf8").replace(/\r?\n/g, "\n");
  vm.runInNewContext(src, {
    window: env.window,
    document: env.document,
    Date: env.window.Date,
  });
  await flushMicrotasks();

  assert.strictEqual(calls.length, 1);
  assert.strictEqual(calls[0], "host:aiGetConfig");
  assert.strictEqual(env.providerNodes[0].hidden, false);

  // Rapid focus + visibilitychange within 15s should be suppressed
  env.window.dispatchEvent(new env.FakeFocusEvent("focus"));
  env.document.hidden = false;
  env.document.dispatchEvent(new env.FakeEvent("visibilitychange"));
  await flushMicrotasks();
  assert.strictEqual(calls.length, 1, "Passive focus/visibilitychange within 15s must be suppressed");

  // After 15s, focus refreshes once and immediate visibilitychange is suppressed
  env.advanceTime(15_000);
  env.window.dispatchEvent(new env.FakeFocusEvent("focus"));
  env.document.dispatchEvent(new env.FakeEvent("visibilitychange"));
  await flushMicrotasks();
  assert.strictEqual(calls.length, 2);

  // Explicit refresh() still runs immediately
  await env.window.morrowAiIndicator.refresh();
  assert.strictEqual(calls.length, 3);
});

test("P1-7 sender-history: two IMAP accounts sharing local id '1042' retain both rows and scope current/resume", () => {
  const merged = senderHistory.pageSenderHistory({
    preferAccountId: "imap-a",
    currentId: "1042",
    currentAccountId: "imap-a",
    accounts: [
      {
        accountId: "imap-a",
        order: 0,
        exhausted: true,
        hits: [{ id: "1042", subject: "Account A msg", listSortTs: 2000, messageId: "<a-1042@example.com>" }],
      },
      {
        accountId: "imap-b",
        order: 1,
        exhausted: true,
        hits: [{ id: "1042", subject: "Account B msg", listSortTs: 1900, messageId: "<b-1042@example.com>" }],
      },
    ],
  });

  assert.strictEqual(merged.rows.length, 2, "Both IMAP accounts with local id 1042 must be retained");
  assert.deepStrictEqual(
    merged.rows.map((r) => [r.accountId, r.id, r.current]),
    [
      ["imap-a", "1042", true],
      ["imap-b", "1042", false],
    ],
  );
  assert.ok(merged.resume.seenIds.includes("1042"), "Legacy resume.seenIds must stay populated");
  assert.ok(merged.resume.seenScopedIds.includes("imap-a\u00001042"));
  assert.ok(merged.resume.seenScopedIds.includes("imap-b\u00001042"));

  // Cross-page resume: imap-a emits id 1042 on page 1; imap-b delivers id 1042 on page 2 and must NOT be dropped
  const p1 = senderHistory.pageSenderHistory({
    preferAccountId: "imap-a",
    accounts: [
      { accountId: "imap-a", order: 0, exhausted: false, hits: [{ id: "1042", subject: "A1", listSortTs: 3000 }] },
      { accountId: "imap-b", order: 1, exhausted: false, hits: [] },
    ],
  });
  assert.strictEqual(p1.rows.length, 1);
  assert.ok(p1.resume.seenIds.includes("1042"));
  assert.deepStrictEqual(p1.resume.seenScopedIds, ["imap-a\u00001042"]);

  const p2 = senderHistory.pageSenderHistory({
    preferAccountId: "imap-a",
    resume: p1.resume,
    accounts: [
      { accountId: "imap-a", order: 0, exhausted: true, hits: [{ id: "1042", subject: "A1 dup", listSortTs: 3000 }] },
      { accountId: "imap-b", order: 1, exhausted: true, hits: [{ id: "1042", subject: "B1 distinct", listSortTs: 2500 }] },
    ],
  });
  assert.strictEqual(p2.rows.length, 1);
  assert.strictEqual(p2.rows[0].accountId, "imap-b");
  assert.strictEqual(p2.rows[0].id, "1042");

  // Same RFC Message-ID AND same local UID 1042 across two accounts: winner records loser in seenScopedIds
  const dedup = senderHistory.pageSenderHistory({
    preferAccountId: "imap-a",
    accounts: [
      { accountId: "imap-a", order: 0, exhausted: true, hits: [{ id: "1042", listSortTs: 4000, messageId: "<same@example.com>" }] },
      { accountId: "imap-b", order: 1, exhausted: true, hits: [{ id: "1042", listSortTs: 4000, messageId: "<same@example.com>" }] },
    ],
  });
  assert.strictEqual(dedup.rows.length, 1);
  assert.strictEqual(dedup.rows[0].accountId, "imap-a");
  assert.ok(dedup.resume.seenScopedIds.includes("imap-a\u00001042"));
  assert.ok(dedup.resume.seenScopedIds.includes("imap-b\u00001042"));

  // Legacy resume with only seenIds (no seenScopedIds) stays backward-compatible
  const legacy = senderHistory.pageSenderHistory({
    resume: { seenIds: ["legacy-1"], seenRfc: [], buffers: {} },
    accounts: [
      {
        accountId: "imap-a",
        order: 0,
        exhausted: true,
        hits: [
          { id: "legacy-1", listSortTs: 5000 },
          { id: "legacy-2", listSortTs: 4900 },
        ],
      },
    ],
  });
  assert.deepStrictEqual(legacy.rows.map((r) => r.id), ["legacy-2"]);
});

test("CRLF-safe static hygiene for P2-W1-C touched files", () => {
  for (const rel of ["renderer/sent-followup.js", "renderer/ai-provider-indicator.js", "shared/sender-history.js"]) {
    const text = fs.readFileSync(path.join(ROOT, rel), "utf8").replace(/\r?\n/g, "\n");
    assert.strictEqual(text.includes("innerHTML"), false, `${rel} must not use innerHTML`);
  }
});
