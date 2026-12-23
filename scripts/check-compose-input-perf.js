#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");
const appJs = fs.readFileSync(path.join(root, "renderer/app.js"), "utf8").replace(/\r\n/g, "\n");
const recipientSuggest = require(path.join(root, "shared/recipient-suggest.js"));

function extractFunction(source, name) {
  const asyncPrefix = `async function ${name}(`;
  const syncPrefix = `function ${name}(`;
  let start = source.indexOf(asyncPrefix);
  if (start === -1) start = source.indexOf(syncPrefix);
  assert.notEqual(start, -1, `Could not find function ${name} in renderer/app.js`);
  let paren = source.indexOf("(", start);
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
  let brace = source.indexOf("{", paramsEnd);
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
    if (inSingle) {
      if (ch === "\\") { i += 1; continue; }
      if (ch === "'") inSingle = false;
      continue;
    }
    if (inDouble) {
      if (ch === "\\") { i += 1; continue; }
      if (ch === '"') inDouble = false;
      continue;
    }
    if (inTemplate) {
      if (ch === "\\") { i += 1; continue; }
      if (ch === "`") inTemplate = false;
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
  throw new Error(`Unterminated function ${name}`);
}

function makeNode(tag, attrs = {}) {
  const attrMap = new Map(Object.entries(attrs));
  const listeners = new Map();
  const styles = new Map();
  const node = {
    nodeType: 1,
    tagName: String(tag || "div").toUpperCase(),
    id: attrs.id || "",
    className: "",
    hidden: false,
    disabled: false,
    readOnly: false,
    value: "",
    textContent: "",
    dataset: {},
    parentNode: null,
    parentElement: null,
    children: [],
    style: {
      setProperty(prop, val) { styles.set(prop, val); },
      getPropertyValue(prop) { return styles.get(prop) || ""; },
      _map: styles,
    },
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
    replaceChildren(...items) {
      for (const c of node.children) { c.parentNode = null; c.parentElement = null; }
      node.children = [];
      for (const item of items) node.appendChild(item);
    },
    contains(target) {
      let cur = target;
      while (cur) {
        if (cur === node) return true;
        cur = cur.parentNode;
      }
      return false;
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatchEvent(event) {
      const list = listeners.get(event.type) || [];
      for (const fn of list) fn(event);
    },
    closest() { return null; },
    querySelectorAll(selector) {
      const out = [];
      const visit = (el) => {
        for (const child of el.children) {
          if (selector === "button[data-command]" && child.tagName === "BUTTON" && child.hasAttribute("data-command")) out.push(child);
          else if (selector === '[role="option"]' && child.getAttribute("role") === "option") out.push(child);
          else if (selector.includes("[style]") && (child.hasAttribute("style") || child.hasAttribute("data-mail-style") || child.hasAttribute("bgcolor") || (child.tagName === "FONT" && child.hasAttribute("color")))) out.push(child);
          visit(child);
        }
      };
      visit(node);
      return out;
    },
  };
  return node;
}

// 1. Static guardrails: mandatory synchronous flushComposeEditorPending() and cache invalidation hooks.
{
  for (const fnName of [
    "saveDraft",
    "sendMail",
    "openComposePreview",
    "scheduleMail",
    "startDraftWrite",
    "composeSnapshot",
    "requestComposeClose",
    "composePayload",
    "applySuggestedReply",
  ]) {
    const src = extractFunction(appJs, fnName);
    const firstLines = src.split("\n").slice(0, 4).join("\n");
    assert.ok(
      firstLines.includes("flushComposeEditorPending()"),
      `${fnName} must synchronously call flushComposeEditorPending() at its start`
    );
  }
  {
    const writeSrc = extractFunction(appJs, "writeComposeBody");
    const firstLines = writeSrc.split("\n").slice(0, 4).join("\n");
    assert.ok(
      firstLines.includes("cancelComposeEditorPending()"),
      "writeComposeBody must synchronously call cancelComposeEditorPending() at its start"
    );
  }
  assert.ok(extractFunction(appJs, "onAccountsUpdated").includes("clearRecipientSuggestCache()"), "onAccountsUpdated must clear recipient suggest cache");
  assert.ok(extractFunction(appJs, "resetRemovedAccountUiState").includes("clearRecipientSuggestCache()"), "resetRemovedAccountUiState must clear recipient suggest cache");
  assert.ok(extractFunction(appJs, "resetRemovedAccountUiState").includes("hideRecipientSuggest()"), "resetRemovedAccountUiState must hide recipient suggest dropdown");
  assert.ok(extractFunction(appJs, "openCompose").includes("clearRecipientSuggestCache()"), "openCompose must clear recipient suggest cache");
  assert.ok(extractFunction(appJs, "requestComposeClose").includes("clearRecipientSuggestCache()"), "requestComposeClose must clear recipient suggest cache");
  assert.ok(!extractFunction(appJs, "paintRecipientSuggest").includes("innerHTML"), "paintRecipientSuggest must never use innerHTML");
}

// 2. Compose editor: revealEditorStyles quote skipping, 120ms debounce + flush, rAF paintFormatState coalescing.
{
  const timers = new Map();
  let nextTimerId = 1;
  const rafQueue = [];
  let useRaf = true;

  let selectionRange = null;
  let queryCommandStateCalls = 0;
  const appliedStyles = [];

  const editor = makeNode("div", { id: "compose-editor" });
  const bar = makeNode("div", { id: "compose-format" });
  const boldBtn = makeNode("button", { "data-command": "bold" });
  bar.appendChild(boldBtn);

  const authored = makeNode("p");
  const styledSpan = makeNode("span", { style: "color: #114488" });
  const fontNode = makeNode("font", { color: "#225599", bgcolor: "#ffeeaa" });
  authored.appendChild(styledSpan);
  authored.appendChild(fontNode);
  editor.appendChild(authored);

  const quote = makeNode("div", { "data-compose-reply-quote": "1" });
  for (let i = 0; i < 500; i += 1) {
    quote.appendChild(makeNode("span", { style: `color: #${String(i).padStart(6, "0")}` }));
  }
  editor.appendChild(quote);

  const sandbox = {
    state: { composeSession: 1 },
    document: {
      activeElement: editor,
      getSelection() {
        if (!selectionRange) return { rangeCount: 0 };
        return { rangeCount: 1, getRangeAt: () => selectionRange };
      },
      queryCommandState() {
        queryCommandStateCalls += 1;
        return true;
      },
    },
    window: {
      morrowMailSanitizer: {
        inlineStyle(el) { return el.getAttribute("data-mail-style") || el.getAttribute("style") || ""; },
        applyEditorStyle(el, css) { appliedStyles.push({ el, css }); },
        color(val) { return val || ""; },
      },
    },
    setTimeout(fn, delay) {
      const id = nextTimerId++;
      timers.set(id, { fn, delay });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
    get requestAnimationFrame() {
      if (!useRaf) return undefined;
      return (cb) => {
        rafQueue.push(cb);
        return rafQueue.length;
      };
    },
    rememberEditorRange() { return null; },
    restoreEditorRange() {},
    paintColorSwatch() {},
    applyComposeCommand() {},
    pastedImageFiles() { return []; },
    pastedHtmlNonImageText() { return false; },
    attachPastedComposeImages() {},
    insertComposeMarkup() {},
    reportRemovedPastedImages() {},
    toHtml(s) { return s; },
    steppedComposeFontSize() { return "3"; },
    bindComposeTextColor() {},
  };

  const composeBlock = [
    "const COMPOSE_INPUT_DEBOUNCE_MS = 120;",
    "let composeEditorInputTimer = 0;",
    "let composeEditorPendingFlush = null;",
    "const formatStateRafByBar = new WeakMap();",
    extractFunction(appJs, "cancelComposeEditorPending"),
    extractFunction(appJs, "flushComposeEditorPending"),
    extractFunction(appJs, "scheduleComposeEditorInput"),
    extractFunction(appJs, "editorHasAttr"),
    extractFunction(appJs, "editorSelectionInside"),
    extractFunction(appJs, "revealEditorStyles"),
    extractFunction(appJs, "paintFormatState"),
    extractFunction(appJs, "scheduleFormatStatePaint"),
    extractFunction(appJs, "bindRichEditor"),
  ].join("\n\n");

  const ctx = vm.createContext(sandbox);
  vm.runInContext(composeBlock, ctx);

  // 2a. Untouched quote subtree skipped completely.
  selectionRange = { commonAncestorContainer: styledSpan };
  appliedStyles.length = 0;
  ctx.revealEditorStyles(editor);
  assert.equal(appliedStyles.length, 1, "Only authored styled span should be visited when quote is untouched");
  assert.equal(appliedStyles[0].el, styledSpan);
  assert.equal(fontNode.style.getPropertyValue("color"), "#225599");
  assert.equal(fontNode.style.getPropertyValue("background-color"), "#ffeeaa");

  // 2b. Touched quote (selection inside quote) IS revealed.
  selectionRange = { commonAncestorContainer: quote.children[0] };
  appliedStyles.length = 0;
  ctx.revealEditorStyles(editor);
  assert.equal(appliedStyles.length, 501, "Quote subtree should be traversed when selection is inside quote");

  // 2b-2. P1-4: Select-All / cross-region selection intersecting quote reveals quote (both intersectsNode and minimal mock range).
  selectionRange = {
    commonAncestorContainer: editor,
    collapsed: false,
    intersectsNode(n) { return n === quote; },
  };
  appliedStyles.length = 0;
  ctx.revealEditorStyles(editor);
  assert.equal(appliedStyles.length, 501, "Select-All / cross-region range intersecting quote must traverse quote");

  selectionRange = {
    commonAncestorContainer: editor,
    collapsed: false,
    intersectsNode() { return false; },
  };
  appliedStyles.length = 0;
  ctx.revealEditorStyles(editor);
  assert.equal(appliedStyles.length, 1, "Range not intersecting quote must still skip quote subtree");

  selectionRange = { commonAncestorContainer: editor, collapsed: false };
  appliedStyles.length = 0;
  ctx.revealEditorStyles(editor);
  assert.equal(appliedStyles.length, 501, "Non-collapsed minimal mock range spanning editor must traverse quote");

  selectionRange = { commonAncestorContainer: editor, collapsed: true };
  appliedStyles.length = 0;
  ctx.revealEditorStyles(editor);
  assert.equal(appliedStyles.length, 1, "Collapsed minimal mock range on editor must skip quote subtree");

  // 2c. 120ms debounce + synchronous flushComposeEditorPending().
  selectionRange = { commonAncestorContainer: styledSpan };
  let syncCount = 0;
  ctx.bindRichEditor(bar, editor, () => { syncCount += 1; });
  appliedStyles.length = 0;
  for (let i = 0; i < 5; i += 1) editor.dispatchEvent({ type: "input" });
  assert.equal(syncCount, 0, "Rapid input events must be debounced");
  assert.equal(appliedStyles.length, 0, "revealEditorStyles must be debounced on rapid input");
  assert.equal(timers.size, 1, "Exactly one debounce timer should be active");
  assert.equal([...timers.values()][0].delay, 120, "Debounce delay must be 120ms");

  assert.equal(ctx.flushComposeEditorPending(), true, "flushComposeEditorPending must return true when work is pending");
  assert.equal(timers.size, 0, "flushComposeEditorPending must clear pending timer");
  assert.equal(syncCount, 1, "flushComposeEditorPending must synchronously flush onInput once");
  assert.equal(appliedStyles.length, 1, "flushComposeEditorPending must synchronously reveal authored styles");
  assert.equal(ctx.flushComposeEditorPending(), false, "Second flush must be a no-op");

  // 2d. rAF coalescing of paintFormatState(bar) + sync fallback when rAF is absent.
  queryCommandStateCalls = 0;
  editor.dispatchEvent({ type: "keyup" });
  editor.dispatchEvent({ type: "keyup" });
  editor.dispatchEvent({ type: "mouseup" });
  assert.equal(rafQueue.length, 1, "Multiple keyup/mouseup events in one frame must coalesce into 1 rAF");
  assert.equal(queryCommandStateCalls, 0, "paintFormatState must wait for rAF callback");
  rafQueue.shift()();
  assert.equal(queryCommandStateCalls, 1, "paintFormatState must run once on rAF");
  assert.equal(boldBtn.getAttribute("aria-pressed"), "true");

  useRaf = false;
  queryCommandStateCalls = 0;
  editor.dispatchEvent({ type: "keyup" });
  assert.equal(queryCommandStateCalls, 1, "paintFormatState must fall back synchronously when rAF is unavailable");
}

// 3. Recipient autocomplete: prefix cache, anti-flicker + busy state, monotonic generation guard, 64-entry bound, account clear.
(async () => {
  const timers = new Map();
  let nextTimerId = 1;
  const ipcCalls = [];
  const pendingIpc = new Map();

  const box = makeNode("div", { id: "recipient-suggest" });
  box.hidden = true;
  const input = makeNode("input", { id: "compose-to" });
  const fieldRow = makeNode("div");
  input.closest = () => fieldRow;

  const nodesById = new Map([
    ["recipient-suggest", box],
    ["compose-to", input],
  ]);

  let hideCalls = 0;
  const sandbox = {
    state: { accountId: "acct-1", composeMeta: { accountId: "acct-1" } },
    composeAccount() { return { id: sandbox.state.composeMeta.accountId }; },
    document: {
      activeElement: input,
      getElementById(id) { return nodesById.get(id) || null; },
      createElement(tag) { return makeNode(tag); },
      createElementNS(_ns, tag) { return makeNode(tag); },
    },
    window: {
      morrowRecipientSuggest: recipientSuggest,
      morrowComposeRecipientMove: null,
      morrowComposeRecipientPaste: null,
    },
    strokeIcon() { return makeNode("svg"); },
    setTimeout(fn, delay) {
      const id = nextTimerId++;
      timers.set(id, { fn, delay });
      return id;
    },
    clearTimeout(id) { timers.delete(id); },
    call(channel, payload) {
      ipcCalls.push({ channel, payload });
      return new Promise((resolve, reject) => {
        const list = pendingIpc.get(payload.query) || [];
        list.push({ resolve, reject });
        pendingIpc.set(payload.query, list);
      });
    },
  };

  const suggestBlock = [
    "const RECIPIENT_SUGGEST_CACHE_MAX = 64;",
    "const recipientSuggestCache = new Map();",
    "let recipientSuggestCacheEpoch = 0;",
    "let recipientSuggestGen = 0;",
    "let recipientSuggestTimer = 0;",
    "let recipientSuggestIndex = -1;",
    "let recipientSuggestRows = [];",
    "let recipientSuggestInput = null;",
    "let recipientSuggestEscape = false;",
    "let recipientSuggestSnapshot = null;",
    "let recipientSuggestChoiceEvent = null;",
    extractFunction(appJs, "recipientSuggestApi"),
    extractFunction(appJs, "recipientSuggestAccountId"),
    extractFunction(appJs, "recipientSuggestCacheKey"),
    extractFunction(appJs, "recipientSuggestCacheGet"),
    extractFunction(appJs, "recipientSuggestCacheSet"),
    extractFunction(appJs, "clearRecipientSuggestCache"),
    extractFunction(appJs, "setRecipientSuggestBusy"),
    extractFunction(appJs, "filterRecipientSuggestRows"),
    extractFunction(appJs, "hideRecipientSuggest"),
    extractFunction(appJs, "recipientSuggestRange"),
    extractFunction(appJs, "recipientSuggestIsCurrent"),
    extractFunction(appJs, "scheduleRecipientSuggest"),
    extractFunction(appJs, "loadRecipientSuggest"),
    extractFunction(appJs, "recipientSuggestIcon"),
    extractFunction(appJs, "paintRecipientSuggest"),
  ].join("\n\n");

  const ctx = vm.createContext(sandbox);
  vm.runInContext(suggestBlock, ctx);

  const origHide = ctx.hideRecipientSuggest;
  ctx.hideRecipientSuggest = () => { hideCalls += 1; return origHide(); };

  const flushTimers = () => {
    const entries = [...timers.entries()];
    timers.clear();
    for (const [, t] of entries) t.fn();
  };
  const resolveIpc = async (query, payload) => {
    const list = pendingIpc.get(query) || [];
    const req = list.shift();
    assert.ok(req, `Expected pending IPC for query ${query}`);
    req.resolve(Array.isArray(payload) ? { suggestions: payload } : payload);
    await Promise.resolve();
    await Promise.resolve();
  };

  // 3a. Initial query "al" paints Alice & Alex.
  input.value = "al";
  input.selectionStart = 2;
  input.selectionEnd = 2;
  ctx.scheduleRecipientSuggest(input);
  flushTimers();
  assert.equal(ipcCalls.length, 1);
  await resolveIpc("al", [
    { name: "Alice Wong", email: "alice@example.com" },
    { name: "Alex Chen", email: "alex@example.com" },
  ]);
  assert.equal(box.hidden, false, "Suggest box should be visible after initial fetch");
  assert.equal(box.children.length, 2);
  assert.equal(box.getAttribute("aria-busy"), null);

  // 3b. Continuous typing "ali" keeps matching list visible + sets busy state without calling hideRecipientSuggest().
  hideCalls = 0;
  input.value = "ali";
  input.selectionStart = 3;
  input.selectionEnd = 3;
  ctx.scheduleRecipientSuggest(input);
  assert.equal(hideCalls, 0, "Continuous typing must NOT hide/flicker the open suggestion list");
  assert.equal(box.hidden, false, "Suggest box must remain open while typing");
  assert.equal(box.getAttribute("aria-busy"), "true", "Suggest box must indicate subtle busy state while fetching");
  assert.equal(box.children.length, 1, "Retained list should filter down to matching Alice");
  assert.equal(box.children[0].dataset.email, "alice@example.com");

  flushTimers();
  assert.equal(ipcCalls.length, 2);
  await resolveIpc("ali", [{ name: "Alice Wong", email: "alice@example.com" }]);
  assert.equal(box.hidden, false);
  assert.equal(box.getAttribute("aria-busy"), null, "Busy state must clear after fresh response");

  // 3c. Cache hit on "al": 0 IPC calls, instant paint, no hide.
  hideCalls = 0;
  input.value = "al";
  input.selectionStart = 2;
  input.selectionEnd = 2;
  ctx.scheduleRecipientSuggest(input);
  assert.equal(hideCalls, 0);
  assert.equal(ipcCalls.length, 2, "Cached prefix must not issue a duplicate IPC call");
  assert.equal(box.hidden, false);
  assert.equal(box.children.length, 2);
  assert.equal(box.getAttribute("aria-busy"), null);

  // 3d. Monotonic generation ID protects against out-of-order async responses.
  input.value = "bo";
  input.selectionStart = 2;
  input.selectionEnd = 2;
  ctx.scheduleRecipientSuggest(input);
  flushTimers();
  assert.equal(ipcCalls.length, 3);

  input.value = "bob";
  input.selectionStart = 3;
  input.selectionEnd = 3;
  ctx.scheduleRecipientSuggest(input);
  flushTimers();
  assert.equal(ipcCalls.length, 4);

  // Newer "bob" resolves first, then stale "bo" resolves late.
  await resolveIpc("bob", [{ name: "Bob Li", email: "bob@example.com" }]);
  assert.equal(box.children.length, 1);
  assert.equal(box.children[0].dataset.email, "bob@example.com");

  await resolveIpc("bo", [{ name: "Boris Old", email: "boris@example.com" }]);
  assert.equal(box.children.length, 1, "Stale out-of-order response must not overwrite newer suggestions");
  assert.equal(box.children[0].dataset.email, "bob@example.com");

  // 3e. Account scoping & bounded cache <= 64 entries + clearRecipientSuggestCache().
  sandbox.state.composeMeta.accountId = "acct-2";
  input.value = "al";
  input.selectionStart = 2;
  input.selectionEnd = 2;
  ctx.scheduleRecipientSuggest(input);
  flushTimers();
  assert.equal(ipcCalls.length, 5, "Switching accountId must not hit another account's cached prefix");

  ctx.clearRecipientSuggestCache();
  assert.equal(vm.runInContext("recipientSuggestCache.size", ctx), 0, "clearRecipientSuggestCache must empty cache");

  for (let i = 0; i < 70; i += 1) {
    ctx.recipientSuggestCacheSet(`acct-1\0p${i}`, [{ name: `User ${i}`, email: `u${i}@example.com` }]);
  }
  assert.equal(vm.runInContext("recipientSuggestCache.size", ctx), 64, "Cache must be bounded to <= 64 entries");
  assert.equal(ctx.recipientSuggestCacheGet("acct-1\0p0"), null, "Oldest entry must be evicted");
  assert.ok(ctx.recipientSuggestCacheGet("acct-1\0p69"), "Newest entry must be retained");

  // 3f. P1-1: Non-matching query (retained.length === 0) clears stale rows/index/aria and hides box before scheduling new query.
  pendingIpc.clear();
  ctx.clearRecipientSuggestCache();
  sandbox.state.composeMeta.accountId = "acct-1";
  input.value = "al";
  input.selectionStart = 2;
  input.selectionEnd = 2;
  ctx.scheduleRecipientSuggest(input);
  flushTimers();
  await resolveIpc("al", [{ name: "Alice Wong", email: "alice@example.com" }]);
  vm.runInContext("recipientSuggestIndex = 0;", ctx);
  input.setAttribute("aria-activedescendant", "recipient-suggest-0");
  assert.equal(box.hidden, false);

  const ipcBeforeNonMatch = ipcCalls.length;
  input.value = "zz";
  input.selectionStart = 2;
  input.selectionEnd = 2;
  ctx.scheduleRecipientSuggest(input);
  assert.equal(box.hidden, true, "Non-matching query must hide stale suggestion box immediately");
  assert.equal(vm.runInContext("recipientSuggestRows.length", ctx), 0, "Non-matching query must clear recipientSuggestRows");
  assert.equal(vm.runInContext("recipientSuggestIndex", ctx), -1, "Non-matching query must reset recipientSuggestIndex to -1");
  assert.equal(input.getAttribute("aria-expanded"), "false", "Non-matching query must set aria-expanded=false");
  assert.equal(input.getAttribute("aria-activedescendant"), null, "Non-matching query must remove aria-activedescendant");
  assert.equal(box.getAttribute("aria-busy"), null, "Non-matching query must clear busy state while hidden");
  flushTimers();
  assert.equal(ipcCalls.length, ipcBeforeNonMatch + 1, "Non-matching query must still schedule fresh IPC");
  await resolveIpc("zz", [{ name: "Zoe Zhang", email: "zoe@example.com" }]);
  assert.equal(box.hidden, false);
  assert.equal(box.children[0].dataset.email, "zoe@example.com");

  // 3g. P1-2: Background clearRecipientSuggestCache() during in-flight IPC must not strand aria-busy and must not write stale cache.
  input.value = "ca";
  input.selectionStart = 2;
  input.selectionEnd = 2;
  ctx.scheduleRecipientSuggest(input);
  flushTimers();
  assert.equal(box.getAttribute("aria-busy"), "true", "In-flight request sets aria-busy");
  ctx.clearRecipientSuggestCache();
  await resolveIpc("ca", [{ name: "Carol Tan", email: "carol@example.com" }]);
  assert.equal(box.getAttribute("aria-busy"), null, "Background cache clear must NOT strand aria-busy");
  assert.equal(box.hidden, false, "In-flight UI request must still render after background cache invalidation");
  assert.equal(box.children[0].dataset.email, "carol@example.com");
  assert.equal(ctx.recipientSuggestCacheGet("acct-1\0ca"), null, "Pre-invalidation response must NOT be written back to cache");

  // 3h. P1-3: interrupted: true clears busy without caching empty list or overwriting open suggestions.
  input.value = "car";
  input.selectionStart = 3;
  input.selectionEnd = 3;
  ctx.scheduleRecipientSuggest(input);
  flushTimers();
  assert.equal(box.getAttribute("aria-busy"), "true");
  await resolveIpc("car", { interrupted: true, suggestions: [] });
  assert.equal(box.getAttribute("aria-busy"), null, "Interrupted response must clear aria-busy");
  assert.equal(box.hidden, false, "Interrupted response must not hide existing open suggestions");
  assert.equal(box.children[0].dataset.email, "carol@example.com", "Interrupted response must not overwrite existing suggestions");
  assert.equal(ctx.recipientSuggestCacheGet("acct-1\0car"), null, "Interrupted response must not be cached");

  console.log("check-compose-input-perf: PASS");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
