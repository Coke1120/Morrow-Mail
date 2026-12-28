#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");
const appJs = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8").replace(/\r?\n/g, "\n");
const appCss = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8").replace(/\r?\n/g, "\n");

function extractFunction(source, name) {
  const asyncPrefix = `async function ${name}(`;
  const syncPrefix = `function ${name}(`;
  let start = source.indexOf(asyncPrefix);
  if (start === -1) start = source.indexOf(syncPrefix);
  assert.notEqual(start, -1, `Could not find function ${name} in renderer/app.js`);
  const paren = source.indexOf("(", start);
  assert.notEqual(paren, -1, `Missing params for ${name}`);
  let parenDepth = 0;
  let paramsEnd = -1;
  for (let i = paren; i < source.length; i += 1) {
    if (source[i] === "(") parenDepth += 1;
    else if (source[i] === ")") {
      parenDepth -= 1;
      if (parenDepth === 0) { paramsEnd = i; break; }
    }
  }
  assert.notEqual(paramsEnd, -1, `Unterminated params for ${name}`);
  const brace = source.indexOf("{", paramsEnd);
  assert.notEqual(brace, -1, `Missing body for ${name}`);
  let depth = 0;
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let inLineComment = false;
  let inBlockComment = false;
  for (let i = brace; i < source.length; i += 1) {
    const ch = source[i];
    const next = source[i + 1];
    if (inLineComment) { if (ch === "\n") inLineComment = false; continue; }
    if (inBlockComment) { if (ch === "*" && next === "/") { inBlockComment = false; i += 1; } continue; }
    if (inSingle) { if (ch === "\\") { i += 1; continue; } if (ch === "'") inSingle = false; continue; }
    if (inDouble) { if (ch === "\\") { i += 1; continue; } if (ch === '"') inDouble = false; continue; }
    if (inTemplate) { if (ch === "\\") { i += 1; continue; } if (ch === "`") inTemplate = false; continue; }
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
  throw new Error(`Unterminated function ${name}`);
}

function makeClassList(initial = "") {
  const set = new Set(String(initial || "").split(/\s+/).filter(Boolean));
  return {
    add(...names) { for (const n of names) if (n) set.add(n); },
    remove(...names) { for (const n of names) set.delete(n); },
    contains(name) { return set.has(name); },
    toggle(name, force) {
      if (force === undefined) {
        if (set.has(name)) { set.delete(name); return false; }
        set.add(name); return true;
      }
      if (force) set.add(name);
      else set.delete(name);
      return !!force;
    },
    toString() { return [...set].join(" "); },
  };
}

function makeNode(tag, attrs = {}) {
  const attrMap = new Map();
  const listeners = new Map();
  const classList = makeClassList(attrs.className || attrs.class || "");
  const node = {
    nodeType: 1,
    tagName: String(tag || "div").toUpperCase(),
    id: attrs.id || "",
    title: attrs.title || "",
    value: attrs.value || "",
    hidden: false,
    disabled: !!attrs.disabled,
    textContent: attrs.textContent || "",
    dataset: { ...(attrs.dataset || {}) },
    classList,
    parentNode: null,
    parentElement: null,
    children: [],
    focused: 0,
    scrolled: 0,
    clicked: 0,
    get className() { return classList.toString(); },
    set className(val) {
      const next = makeClassList(val);
      node.classList = next;
    },
    get firstElementChild() { return node.children[0] || null; },
    get firstChild() { return node.children[0] || null; },
    hasAttribute(name) { return attrMap.has(name); },
    getAttribute(name) { return attrMap.has(name) ? attrMap.get(name) : null; },
    setAttribute(name, val) {
      attrMap.set(name, String(val));
      if (name === "id") node.id = String(val);
    },
    removeAttribute(name) { attrMap.delete(name); },
    appendChild(child) {
      if (child.parentNode && Array.isArray(child.parentNode.children)) {
        const idx = child.parentNode.children.indexOf(child);
        if (idx >= 0) child.parentNode.children.splice(idx, 1);
      }
      child.parentNode = node;
      child.parentElement = node;
      node.children.push(child);
      return child;
    },
    prepend(child) {
      if (child.parentNode && Array.isArray(child.parentNode.children)) {
        const idx = child.parentNode.children.indexOf(child);
        if (idx >= 0) child.parentNode.children.splice(idx, 1);
      }
      child.parentNode = node;
      child.parentElement = node;
      node.children.unshift(child);
      return child;
    },
    replaceChildren(...items) {
      for (const c of node.children) { c.parentNode = null; c.parentElement = null; }
      node.children = [];
      for (const item of items) node.appendChild(item);
    },
    replaceWith(next) {
      if (!node.parentNode) return;
      const siblings = node.parentNode.children;
      const idx = siblings.indexOf(node);
      if (idx >= 0) {
        next.parentNode = node.parentNode;
        next.parentElement = node.parentElement;
        siblings.splice(idx, 1, next);
        node.parentNode = null;
        node.parentElement = null;
      }
    },
    remove() {
      if (!node.parentNode) return;
      const siblings = node.parentNode.children;
      const idx = siblings.indexOf(node);
      if (idx >= 0) siblings.splice(idx, 1);
      node.parentNode = null;
      node.parentElement = null;
    },
    contains(target) {
      let cur = target;
      while (cur) {
        if (cur === node) return true;
        cur = cur.parentNode;
      }
      return false;
    },
    matches(selector) {
      for (const part of String(selector).split(",").map((s) => s.trim())) {
        if (part === ".message-row" && node.classList.contains("message-row")) return true;
        if (part === ".row-actions" && node.classList.contains("row-actions")) return true;
        if (part === ".row-star-overlay" && node.classList.contains("row-star-overlay")) return true;
        if (part === "button.message" && node.tagName === "BUTTON" && node.classList.contains("message")) return true;
        if (part === "button" && node.tagName === "BUTTON") return true;
        if (part === "span.sr" && node.tagName === "SPAN" && node.classList.contains("sr")) return true;
        if (part === ".gutter" && node.classList.contains("gutter")) return true;
        if (part === ".unread-dot" && node.classList.contains("unread-dot")) return true;
        if (part === ".from" && node.classList.contains("from")) return true;
        if (part === ".star" && node.classList.contains("star")) return true;
        if (part === ".mail-reply-forward" && node.classList.contains("mail-reply-forward")) return true;
        if (part === 'button[data-action="read"]' && node.tagName === "BUTTON" && node.dataset.action === "read") return true;
        if (part === 'button[data-action="star"]' && node.tagName === "BUTTON" && node.dataset.action === "star") return true;
        if (part === '[data-action="suggest"]' && node.dataset.action === "suggest") return true;
        if (part === '[data-action="summary"]' && node.dataset.action === "summary") return true;
        if (part === "button.calendar-search-result" && node.tagName === "BUTTON" && node.classList.contains("calendar-search-result")) return true;
        if (part === '#message-list' && node.id === "message-list") return true;
      }
      return false;
    },
    closest(selector) {
      let cur = node;
      while (cur) {
        if (cur.matches(selector)) return cur;
        cur = cur.parentNode;
      }
      return null;
    },
    querySelector(selector) {
      if (selector === ":scope > span.sr") {
        return node.children.find((c) => c.tagName === "SPAN" && c.classList.contains("sr")) || null;
      }
      if (selector === '[data-mail-column="subject"] .mail-reply-forward') {
        const subjectCol = node.querySelector('[data-mail-column="subject"]');
        return subjectCol ? subjectCol.querySelector(".mail-reply-forward") : null;
      }
      if (selector === '[data-mail-column="subject"]') {
        let found = null;
        const walk = (el) => {
          for (const c of el.children) {
            if (found) return;
            if (c.dataset.mailColumn === "subject") { found = c; return; }
            walk(c);
          }
        };
        walk(node);
        return found;
      }
      let found = null;
      const visit = (el) => {
        for (const c of el.children) {
          if (found) return;
          if (c.matches(selector)) { found = c; return; }
          visit(c);
        }
      };
      visit(node);
      return found;
    },
    querySelectorAll(selector) {
      const out = [];
      const visit = (el) => {
        for (const c of el.children) {
          if (c.matches(selector)) out.push(c);
          visit(c);
        }
      };
      visit(node);
      return out;
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatchEvent(event) {
      for (const fn of listeners.get(event.type) || []) fn(event);
    },
    focus() { node.focused += 1; },
    scrollIntoView() { node.scrolled += 1; },
    click() { node.clicked += 1; },
  };
  for (const [k, v] of Object.entries(attrs)) {
    if (!["className", "class", "dataset", "disabled", "textContent", "title", "value", "id"].includes(k)) {
      attrMap.set(k, String(v));
    }
  }
  return node;
}

// 1. Static guardrails: #list-filter 180ms preserved, no innerHTML in patchMessageRow, CSS <=800px clamps, resize rAF.
{
  const patchSrc = extractFunction(appJs, "patchMessageRow");
  assert.ok(!patchSrc.includes("innerHTML"), "patchMessageRow must never use innerHTML");
  assert.ok(appJs.includes("const CALENDAR_SEARCH_DEBOUNCE_MS = 150;"), "calendar search must use 150ms debounce");
  assert.ok(appJs.includes('window.addEventListener("resize", coalesceResize('), "resize layout listeners must use coalesceResize");
  // Preserve #list-filter 180ms debounce untouched
  const applyListFilterSrc = extractFunction(appJs, "applyListFilter");
  assert.ok(applyListFilterSrc.includes(", 180);"), "#list-filter 180ms debounce must remain intact");
  // Responsive <=800px sidebar clamp & horizontal overflow prevention
  const mediaIdx = appCss.indexOf("@media (max-width: 800px)");
  assert.notEqual(mediaIdx, -1, "app.css must contain @media (max-width: 800px)");
  const mediaBlock = appCss.slice(mediaIdx, mediaIdx + 900);
  assert.ok(mediaBlock.includes('html[data-nav="expanded"]'), "<=800px media query must clamp expanded nav rail width");
  assert.ok(mediaBlock.includes("grid-template-columns: minmax(0, 1fr)"), "<=800px .shell must use minmax(0, 1fr)");
  assert.ok(mediaBlock.includes("min-width: 0"), "<=800px layout containers must enforce min-width: 0");
}

// 2. Fine-grained patchMessageRow(accountId, id, patch) + paintStars fallback rules.
{
  function makeRowFixture(email) {
    const row = makeNode("div", { className: "message-row", dataset: { emailId: email.id, accountId: email.accountId } });
    row.mailMessage = email;
    const button = makeNode("button", { className: email.unread ? "message unread" : "message" });
    if (email.unread) button.appendChild(makeNode("span", { className: "sr", textContent: "Unread" }));
    const gutter = makeNode("span", { className: "gutter" });
    if (email.unread) gutter.appendChild(makeNode("span", { className: "unread-dot" }));
    const from = makeNode("span", { className: "from", textContent: email.from || "Alice" });
    const subjectCol = makeNode("span", { dataset: { mailColumn: "subject" } });
    subjectCol.appendChild(makeNode("span", { className: "mail-reply-forward", textContent: "" }));
    button.appendChild(gutter);
    button.appendChild(from);
    button.appendChild(subjectCol);
    const actions = makeNode("div", { className: "row-actions" });
    const starBtn = makeNode("button", { dataset: { action: "star" }, "aria-pressed": String(!!email.isStarred), "aria-label": email.isStarred ? "Unstar" : "Star" });
    const readBtn = makeNode("button", { dataset: { action: "read" }, "aria-label": email.unread ? "Mark read" : "Mark unread", title: email.unread ? "Mark read" : "Mark unread" });
    readBtn.appendChild(makeNode("svg"));
    actions.appendChild(starBtn);
    actions.appendChild(readBtn);
    row.appendChild(button);
    row.appendChild(actions);
    return { row, button, starBtn, readBtn };
  }

  let renderListCalls = 0;
  let renderReaderCalls = 0;
  let selectionBarCalls = 0;
  let activeFolder = { id: "INBOX", view: null };
  const email1 = { id: "m1", accountId: "acc-1", unread: true, isRead: false, isStarred: false, replied: false, forwarded: false };
  const fx1 = makeRowFixture(email1);
  const initialStamp = "INBOX\x01Alice\x01Bob\x01Hello\x01Snip\x01\x01\x012026-12-23\x011\x010\x010\x010\x01date,sender,subject\x01\x01\x01\x0124h\x01iso";
  const cached1 = { row: fx1.row, stamp: initialStamp, starred: false, replied: false, forwarded: false };

  const sandbox = {
    state: { query: "", outbox: false, allInbox: false, allInboxUnreadOnly: false, allInboxStarredOnly: false, emails: [email1], email: null, thread: [], selectedIds: [] },
    messageRows: new Map([["acc-1\0m1", cached1]]),
    visibleMessageRows: new Map([["m1", cached1]]),
    document: { createElement: (tag) => makeNode(tag) },
    selectedFolderNode: () => activeFolder,
    starIcon: (filled) => makeNode("svg", { textContent: filled ? "star-on" : "star-off" }),
    rowIcon: (label) => makeNode("svg", { textContent: `icon:${label}` }),
    mailReplyForwardCell: (m) => makeNode("span", { className: "mail-reply-forward", textContent: `${m.replied ? "R" : ""}${m.forwarded ? "F" : ""}` }),
    renderList: () => { renderListCalls += 1; },
    renderReader: () => { renderReaderCalls += 1; },
    paintSelectionBar: () => { selectionBarCalls += 1; },
    focusAction: () => {},
  };
  vm.createContext(sandbox);
  vm.runInContext([
    extractFunction(appJs, "paintRowStar"),
    extractFunction(appJs, "patchRowStampUnread"),
    extractFunction(appJs, "patchMessageRow"),
    extractFunction(appJs, "eachStarRow"),
    extractFunction(appJs, "paintStars"),
  ].join("\n"), sandbox);

  // O(1) patch unread -> read, star -> true, replied -> true, ariaLabel
  const ok1 = sandbox.patchMessageRow("acc-1", "m1", { unread: false, isStarred: true, replied: true, forwarded: true, ariaLabel: "Updated label" });
  assert.equal(ok1, true, "patchMessageRow should succeed in O(1) for standard Inbox");
  assert.equal(renderListCalls, 0, "patchMessageRow must not call renderList");
  assert.equal(fx1.button.classList.contains("unread"), false);
  assert.equal(fx1.button.querySelector(":scope > span.sr"), null);
  assert.equal(fx1.button.querySelector(".unread-dot"), null);
  assert.equal(fx1.readBtn.getAttribute("aria-label"), "Mark unread");
  assert.equal(fx1.readBtn.firstElementChild.textContent, "icon:Mark unread");
  assert.equal(fx1.starBtn.getAttribute("aria-pressed"), "true");
  assert.equal(fx1.starBtn.getAttribute("aria-label"), "Unstar");
  assert.equal(fx1.row.querySelector('[data-mail-column="subject"] .mail-reply-forward').textContent, "RF");
  assert.equal(fx1.button.getAttribute("aria-label"), "Updated label");
  assert.equal(cached1.stamp.split("\x01")[8], "0", "cached row stamp unread flag must update in place");

  // Patch unread back to true restores .unread, .sr, .unread-dot, stamp=1
  const ok2 = sandbox.patchMessageRow("acc-1", "m1", { unread: true });
  assert.equal(ok2, true);
  assert.equal(fx1.button.classList.contains("unread"), true);
  assert.equal(fx1.button.querySelector(":scope > span.sr")?.textContent, "Unread");
  assert.ok(fx1.button.querySelector(".unread-dot"));
  assert.equal(cached1.stamp.split("\x01")[8], "1");

  // Cross-account isolation: patching acc-2/m1 must not mutate acc-1/m1 via visibleMessageRows fallback
  assert.equal(sandbox.patchMessageRow("acc-2", "m1", { unread: false, isStarred: false }), false, "different accountId with same message id must not patch acc-1 row");
  assert.equal(fx1.button.classList.contains("unread"), true, "acc-1 unread state must remain intact");
  assert.equal(cached1.starred, true, "acc-1 starred state must remain intact");

  // paintStars uses O(1) patch in Inbox (0 renderList calls) and syncs selection bar when rows are selected
  sandbox.state.selectedIds = ["m1"];
  sandbox.paintStars([email1], false, false);
  assert.equal(renderListCalls, 0, "paintStars in Inbox should use patchMessageRow without renderList");
  assert.equal(cached1.starred, false);
  assert.equal(selectionBarCalls, 1, "paintStars must call paintSelectionBar when selectedIds is non-empty");
  sandbox.state.selectedIds = [];

  // Unread-only view falls back to renderList (patchMessageRow returns false)
  activeFolder = { id: "UNREAD", view: { unread: true } };
  assert.equal(sandbox.patchMessageRow("acc-1", "m1", { unread: false }), false, "Unread-only view must fall back to renderList");

  // Starred-only view falls back to renderList on paintStars
  activeFolder = { id: "STARRED", view: { flagged: true } };
  assert.equal(sandbox.patchMessageRow("acc-1", "m1", { isStarred: true }), false, "Starred-only view must fall back to renderList");
  sandbox.paintStars([email1], true, false);
  assert.equal(renderListCalls, 1, "paintStars in Starred-only view must fall back to renderList");
  assert.equal(renderReaderCalls, 0);
}

// 3. #calendar-search-input 150ms debounce + flush on Enter/Arrow + cancel on clearCalendarSearch.
{
  const timers = new Map();
  let nextTimerId = 1;
  let paintCalls = 0;
  let openCalls = 0;

  const input = makeNode("input", { id: "calendar-search-input" });
  const clearBtn = makeNode("button", { id: "calendar-search-clear" });
  const resultsEl = makeNode("div", { id: "calendar-search-results" });

  const sandbox = {
    calendarSearchScopeKey: "s1",
    currentCalendarScopeKey: () => "s1",
    $: (id) => ({ "calendar-search-input": input, "calendar-search-clear": clearBtn, "calendar-search-results": resultsEl }[id] || null),
    setTimeout(fn, delay) { const id = nextTimerId++; timers.set(id, { fn, delay }); return id; },
    clearTimeout(id) { timers.delete(id); },
    paintCalendarSearch() { paintCalls += 1; },
    currentCalendarSearchMatches: () => ({ canSearch: true, query: input.value, results: [{ event: { id: "ev-1" } }] }),
    openCalendarSearchResult() { openCalls += 1; },
    document: { activeElement: input },
  };
  vm.createContext(sandbox);
  vm.runInContext([
    "const CALENDAR_SEARCH_DEBOUNCE_MS = 150; let calendarSearchTimer = null;",
    extractFunction(appJs, "isImeComposing"),
    extractFunction(appJs, "cancelCalendarSearchDebounce"),
    extractFunction(appJs, "flushCalendarSearchDebounce"),
    extractFunction(appJs, "clearCalendarSearch"),
    extractFunction(appJs, "wireCalendarSearch"),
  ].join("\n"), sandbox);

  sandbox.wireCalendarSearch();
  input.value = "s";
  input.dispatchEvent({ type: "input" });
  input.value = "st";
  input.dispatchEvent({ type: "input" });
  input.value = "standup";
  input.dispatchEvent({ type: "input" });
  assert.equal(paintCalls, 0, "calendar search input must debounce before painting");
  assert.equal(timers.size, 1, "rapid typing must coalesce to a single timer");
  const [[tid, tEntry]] = [...timers.entries()];
  assert.equal(tEntry.delay, 150, "calendar search debounce delay must be 150ms");
  timers.delete(tid);
  tEntry.fn();
  assert.equal(paintCalls, 1, "firing 150ms timer must paint once");

  // Enter flushes pending debounce immediately
  input.value = "design";
  input.dispatchEvent({ type: "input" });
  assert.equal(timers.size, 1);
  input.dispatchEvent({ type: "keydown", key: "Enter", isComposing: false, preventDefault() {} });
  assert.equal(timers.size, 0, "Enter must flush pending calendar search debounce");
  assert.equal(paintCalls, 2);
  assert.equal(openCalls, 1);

  // clearCalendarSearch cancels pending debounce
  input.value = "cancel-me";
  input.dispatchEvent({ type: "input" });
  assert.equal(timers.size, 1);
  sandbox.clearCalendarSearch();
  assert.equal(timers.size, 0, "clearCalendarSearch must cancel pending debounce");
  assert.equal(paintCalls, 2);
}

// 4. Scoped aria-busy & keyed in-flight locks in guard(fn, scopeOpts).
(async () => {
  const statusMessages = [];
  const sandbox = {
    state: { busy: false },
    $: () => null,
    showStatus: (msg, err) => statusMessages.push({ msg, err }),
  };
  vm.createContext(sandbox);
  vm.runInContext([
    "const buttonBusyCounts = new WeakMap();",
    extractFunction(appJs, "setButtonBusy"),
    "const inFlightKeys = new Set();",
    extractFunction(appJs, "guard"),
  ].join("\n"), sandbox);

  const btnA = makeNode("button");
  const btnB = makeNode("button");
  const preDisabledBtn = makeNode("button", { disabled: true });
  let releaseA;
  let releaseB;
  const gateA = new Promise((r) => { releaseA = r; });
  const gateB = new Promise((r) => { releaseB = r; });
  let ranA = 0;
  let ranB = 0;

  const pA = sandbox.guard(async () => { ranA += 1; await gateA; }, { key: "msg-action:star:acc-1\0m1", button: btnA });
  const pADup = sandbox.guard(async () => { ranA += 99; }, { key: "msg-action:star:acc-1\0m1", button: btnA });
  const pB = sandbox.guard(async () => { ranB += 1; await gateB; }, { key: "msg-action:star:acc-1\0m2", button: btnB });

  assert.equal(sandbox.state.busy, false, "keyed guard must not set global state.busy");
  assert.equal(ranA, 1, "duplicate click on same key must be ignored while in flight");
  assert.equal(ranB, 1, "different key must run concurrently");
  assert.equal(btnA.getAttribute("aria-busy"), "true");
  assert.equal(btnA.disabled, true);
  assert.equal(btnB.getAttribute("aria-busy"), "true");
  assert.equal(btnB.disabled, true);

  releaseA();
  await pA;
  await pADup;
  assert.equal(btnA.getAttribute("aria-busy"), "false");
  assert.equal(btnA.disabled, false);
  assert.equal(btnB.getAttribute("aria-busy"), "true", "releasing key A must not disturb key B");

  releaseB();
  await pB;
  assert.equal(btnB.getAttribute("aria-busy"), "false");
  assert.equal(btnB.disabled, false);

  // Failure restores aria-busy and disabled in finally, and respects pre-disabled buttons
  await sandbox.guard(async () => { throw new Error("boom"); }, { key: "msg-action:read:acc-1\0m1", button: preDisabledBtn });
  assert.equal(preDisabledBtn.getAttribute("aria-busy"), "false");
  assert.equal(preDisabledBtn.disabled, true, "pre-disabled button must remain disabled after finally");
  assert.equal(statusMessages.length, 1);
  assert.match(statusMessages[0].msg, /boom/);

  // Global guard (no key) serializes via state.busy
  let releaseGlobal;
  const globalGate = new Promise((r) => { releaseGlobal = r; });
  let globalRuns = 0;
  const pG1 = sandbox.guard(async () => { globalRuns += 1; await globalGate; });
  const pG2 = sandbox.guard(async () => { globalRuns += 99; });
  assert.equal(sandbox.state.busy, true);
  assert.equal(globalRuns, 1);
  releaseGlobal();
  await pG1;
  await pG2;
  assert.equal(sandbox.state.busy, false);

  // 5. O(1) Mail-list keyboard (ArrowDown/ArrowUp/Home/End) with zero querySelectorAll scans.
  {
    const messagesEl = makeNode("div", { id: "messages" });
    const listEl = makeNode("div", { id: "message-list" });
    messagesEl.appendChild(listEl);
    let qsaCalls = 0;
    messagesEl.querySelectorAll = () => { qsaCalls += 1; return []; };

    const visibleMessageRows = new Map();
    const visibleMessageIndex = new Map();
    const visibleMessageOrder = [];
    const rowButtons = [];
    for (let i = 0; i < 5; i += 1) {
      const id = `row-${i}`;
      const row = makeNode("div", { className: "message-row", dataset: { emailId: id } });
      const btn = makeNode("button", { className: "message" });
      row.appendChild(btn);
      listEl.appendChild(row);
      visibleMessageRows.set(id, { row });
      visibleMessageIndex.set(id, i);
      visibleMessageOrder.push(id);
      rowButtons.push(btn);
    }

    const kbSandbox = {
      state: { view: "mail" },
      visibleMessageRows,
      visibleMessageIndex,
      visibleMessageOrder,
      cursorMessageId: "",
      $: (id) => (id === "messages" ? messagesEl : id === "message-list" ? listEl : null),
      document: { activeElement: listEl, querySelector: () => null },
      readerCurrentId: () => "",
      nextRow: (len, idx, delta) => (idx < 0 ? (delta > 0 ? 0 : len - 1) : Math.max(0, Math.min(len - 1, idx + delta))),
    };
    for (const btn of rowButtons) {
      const origFocus = btn.focus;
      btn.focus = () => { origFocus(); kbSandbox.document.activeElement = btn; };
    }
    vm.createContext(kbSandbox);
    vm.runInContext([
      extractFunction(appJs, "shellBlocked"),
      extractFunction(appJs, "messageButtons"),
      extractFunction(appJs, "isMailListMessageButton"),
      extractFunction(appJs, "visibleRowButtonById"),
      extractFunction(appJs, "applyCursorButton"),
      extractFunction(appJs, "moveCursor"),
      extractFunction(appJs, "moveCursorToEdge"),
      extractFunction(appJs, "onShellKey"),
    ].join("\n"), kbSandbox);

    const keyEv = (key, target) => ({
      key,
      target: target || kbSandbox.document.activeElement,
      metaKey: false, ctrlKey: false, altKey: false, shiftKey: false,
      prevented: false,
      preventDefault() { this.prevented = true; },
    });

    const evDown = keyEv("ArrowDown", listEl);
    kbSandbox.onShellKey(evDown);
    assert.equal(evDown.prevented, true);
    assert.equal(kbSandbox.document.activeElement, rowButtons[0]);
    assert.equal(rowButtons[0].classList.contains("cursor"), true);

    kbSandbox.onShellKey(keyEv("ArrowDown"));
    assert.equal(kbSandbox.document.activeElement, rowButtons[1]);
    assert.equal(rowButtons[0].classList.contains("cursor"), false);
    assert.equal(rowButtons[1].classList.contains("cursor"), true);

    kbSandbox.onShellKey(keyEv("End"));
    assert.equal(kbSandbox.document.activeElement, rowButtons[4], "End must jump to last visible row");
    assert.equal(rowButtons[1].classList.contains("cursor"), false);
    assert.equal(rowButtons[4].classList.contains("cursor"), true);

    kbSandbox.onShellKey(keyEv("Home"));
    assert.equal(kbSandbox.document.activeElement, rowButtons[0], "Home must jump to first visible row");
    assert.equal(rowButtons[4].classList.contains("cursor"), false);
    assert.equal(rowButtons[0].classList.contains("cursor"), true);

    kbSandbox.onShellKey(keyEv("ArrowDown"));
    kbSandbox.onShellKey(keyEv("ArrowUp"));
    assert.equal(kbSandbox.document.activeElement, rowButtons[0]);
    assert.equal(qsaCalls, 0, "O(1) keyboard navigation must not scan DOM with querySelectorAll");
  }

  // 6. rAF resize coalescing + sync fallback without rAF.
  {
    const rafQueue = [];
    let runs = 0;
    const rSandbox = {
      requestAnimationFrame: (cb) => { rafQueue.push(cb); return rafQueue.length; },
    };
    vm.createContext(rSandbox);
    vm.runInContext(extractFunction(appJs, "coalesceResize"), rSandbox);

    const handler = rSandbox.coalesceResize(() => { runs += 1; });
    handler(); handler(); handler(); handler(); handler();
    assert.equal(runs, 0, "coalesceResize must defer until animation frame");
    assert.equal(rafQueue.length, 1, "multiple resize events in one frame must schedule only 1 rAF");
    rafQueue.shift()();
    assert.equal(runs, 1);

    // Sync fallback when requestAnimationFrame is absent
    const syncSandbox = {};
    vm.createContext(syncSandbox);
    vm.runInContext(extractFunction(appJs, "coalesceResize"), syncSandbox);
    let syncRuns = 0;
    const syncHandler = syncSandbox.coalesceResize(() => { syncRuns += 1; });
    syncHandler();
    syncHandler();
    assert.equal(syncRuns, 2, "coalesceResize must safely fall back synchronously when rAF is unavailable");
  }

  // 7. readerButton self-managed fire-and-forget actions (suggest / summary) must not prematurely unlock after 1 microtask.
  {
    const readerPane = makeNode("div", { id: "reader" });
    const email = { id: "m-ai-1", accountId: "acc-1", bodyEpoch: 1 };
    let resolveSuggest;
    let resolveSummary;
    const suggestGate = new Promise((r) => { resolveSuggest = r; });
    const summaryGate = new Promise((r) => { resolveSummary = r; });

    const rbSandbox = {
      state: { busy: false, email, suggestions: null },
      pendingOpenId: "",
      messageSummary: null,
      summarySeq: 0,
      suggestGen: 0,
      document: { createElement: (tag) => makeNode(tag) },
      $: (id) => (id === "reader" ? readerPane : null),
      readerIcon: () => null,
      attachmentAction: (fn) => fn(),
      showStatus: () => {},
      paintSuggestions: () => {},
      suggestionEmail: (e) => ({ id: e.id }),
      suggestionItems: (d) => d?.items || [],
      bodyIdentity: (e) => ({ key: `${e.accountId}:${e.id}`, accountId: e.accountId, id: e.id, bodyEpoch: e.bodyEpoch }),
      summarySource: () => "body",
      clearMessageSummary: () => { rbSandbox.messageSummary = null; },
      summaryMatches: (e, view = rbSandbox.messageSummary) => !!(e && view && view.key === `${e.accountId}:${e.id}`),
      summaryReplyMatches: () => true,
      messageSummaryError: (view, error) => { view.error = error instanceof Error ? error.message : String(error); },
      generateMessageSummary: async () => {},
      call: (channel) => {
        if (channel === "aiDraftWrite:replySuggestions") return suggestGate;
        if (channel === "mail:prepareSummary") return summaryGate;
        return Promise.resolve(null);
      },
    };
    vm.createContext(rbSandbox);
    vm.runInContext([
      "const buttonBusyCounts = new WeakMap();",
      extractFunction(appJs, "setButtonBusy"),
      "const inFlightKeys = new Set();",
      extractFunction(appJs, "guard"),
      extractFunction(appJs, "readerButton"),
      extractFunction(appJs, "requestReplySuggestions"),
      extractFunction(appJs, "syncSuggestControl"),
      extractFunction(appJs, "loadSuggestions"),
      extractFunction(appJs, "paintMessageSummary"),
      extractFunction(appJs, "finishMessageSummary"),
      extractFunction(appJs, "requestMessageSummary"),
    ].join("\n"), rbSandbox);

    const suggestBtn = rbSandbox.readerButton("suggest", "Suggest", () => {
      rbSandbox.requestReplySuggestions(email);
    });
    const summaryBtn = rbSandbox.readerButton("summary", "Summary", () => {
      rbSandbox.requestMessageSummary(email);
    });
    let releaseStar;
    const starGate = new Promise((r) => { releaseStar = r; });
    const starBtn = rbSandbox.readerButton("star", "Star", () => starGate);
    readerPane.appendChild(suggestBtn);
    readerPane.appendChild(summaryBtn);
    readerPane.appendChild(starBtn);

    // Click suggest (fire-and-forget): must stay disabled + aria-busy="true" past microtasks until IPC settles
    suggestBtn.dispatchEvent({ type: "click" });
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(rbSandbox.state.busy, false, "suggest must not hold global state.busy while AI IPC is pending");
    assert.equal(suggestBtn.disabled, true, "suggest button must stay disabled after 1 microtask while request is pending");
    assert.equal(suggestBtn.getAttribute("aria-busy"), "true", "suggest button must keep aria-busy=true after 1 microtask while request is pending");
    resolveSuggest({ items: ["Sounds good!"] });
    await suggestGate;
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(suggestBtn.disabled, false, "suggest button must unlock once request settles");
    assert.equal(suggestBtn.getAttribute("aria-busy"), "false", "suggest button must clear aria-busy once request settles");

    // Click summary (fire-and-forget): must stay disabled + aria-busy="true" past microtasks until IPC settles
    summaryBtn.dispatchEvent({ type: "click" });
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(rbSandbox.state.busy, false, "summary must not hold global state.busy while AI IPC is pending");
    assert.equal(summaryBtn.disabled, true, "summary button must stay disabled after 1 microtask while request is pending");
    assert.equal(summaryBtn.getAttribute("aria-busy"), "true", "summary button must keep aria-busy=true after 1 microtask while request is pending");
    resolveSummary({ planId: "plan-1", needsReview: true, full: { available: true }, excerpt: { available: true }, warnings: [] });
    await summaryGate;
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(summaryBtn.disabled, false, "summary button must unlock once prepareSummary settles");
    assert.equal(summaryBtn.getAttribute("aria-busy"), "false", "summary button must clear aria-busy once prepareSummary settles");

    // Keyed readerButton (star) still uses guard's scoped aria-busy + disabled lifecycle
    starBtn.dispatchEvent({ type: "click" });
    assert.equal(starBtn.disabled, true);
    assert.equal(starBtn.getAttribute("aria-busy"), "true");
    releaseStar();
    await starGate;
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(starBtn.disabled, false);
    assert.equal(starBtn.getAttribute("aria-busy"), "false");
  }

  console.log("PASS check-list-patch-and-busy-ux (7/7 groups)");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
