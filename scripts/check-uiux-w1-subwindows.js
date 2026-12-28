#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");

function createFakeDom() {
  const byId = new Map();
  const doc = {
    activeElement: null,
    getElementById(id) { return byId.get(id) || null; },
    createElement(tag) { return makeEl(tag); },
  };
  function makeEl(tag, id = "") {
    const attrs = new Map();
    const listeners = new Map();
    const classSet = new Set();
    const el = {
      tagName: String(tag).toUpperCase(),
      id,
      hidden: false,
      disabled: false,
      open: false,
      value: "",
      placeholder: "",
      textContent: "",
      className: "",
      children: [],
      parentElement: null,
      classList: {
        add(c) { classSet.add(c); },
        remove(c) { classSet.delete(c); },
        contains(c) { return classSet.has(c); },
      },
      setAttribute(name, val) {
        attrs.set(name, String(val));
        if (name === "id") { el.id = String(val); byId.set(el.id, el); }
      },
      getAttribute(name) { return attrs.has(name) ? attrs.get(name) : null; },
      removeAttribute(name) { attrs.delete(name); },
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(fn);
      },
      dispatchEvent(ev) {
        const list = listeners.get(ev.type) || [];
        for (const fn of list) fn(ev);
        return !ev.defaultPrevented;
      },
      click() {
        if (el.disabled) return;
        const ev = { type: "click", target: el, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
        el.dispatchEvent(ev);
        if (typeof el.onclick === "function") return el.onclick(ev);
      },
      focus() { doc.activeElement = el; },
      showModal() { el.open = true; },
      close() { el.open = false; },
      appendChild(child) {
        child.parentElement = el;
        el.children.push(child);
        if (child.id) byId.set(child.id, child);
        return child;
      },
      append(...nodes) {
        for (const n of nodes) el.appendChild(n);
      },
      insertBefore(node, ref) {
        node.parentElement = el;
        const idx = el.children.indexOf(ref);
        if (idx === -1) el.children.push(node);
        else el.children.splice(idx, 0, node);
        if (node.id) byId.set(node.id, node);
        return node;
      },
      replaceChildren(...nodes) {
        el.children = [];
        for (const n of nodes) el.appendChild(n);
      },
      set innerHTML(_v) {
        throw new Error("innerHTML must not be used in W1-UI-B modules");
      },
    };
    if (id) byId.set(id, el);
    return el;
  }
  doc.body = makeEl("body");
  doc.activeElement = doc.body;
  return { doc, makeEl };
}

function flush() {
  return new Promise(resolve => setImmediate(resolve));
}

function parseHex(hex) {
  const m = String(hex).trim().match(/^#([0-9a-f]{6})$/i);
  assert.ok(m, `Expected 6-digit hex color, got: ${hex}`);
  const n = parseInt(m[1], 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
}

function relLuminance(hex) {
  const [r, g, b] = parseHex(hex).map(c => {
    const s = c / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrastRatio(a, b) {
  const l1 = relLuminance(a);
  const l2 = relLuminance(b);
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

async function testSaveListEscapeAndFocus() {
  const { doc, makeEl } = createFakeDom();
  const reader = makeEl("div", "reader");
  const dialog = makeEl("dialog", "reader-save-list");
  const opener = makeEl("button", "reader-save-list-open");
  makeEl("h2", "reader-save-list-title");
  makeEl("ul", "reader-save-list-files");
  makeEl("p", "reader-save-list-status");
  makeEl("p", "reader-save-list-folder");
  const next = makeEl("button", "reader-save-list-next");
  const back = makeEl("button", "reader-save-list-back");
  const close = makeEl("button", "reader-save-list-close");
  makeEl("button", "reader-save-list-cancel");
  doc.body.append(reader, dialog, opener);

  const calls = [];
  let items = [];
  let releaseSave;
  const ctx = vm.createContext({
    document: doc,
    window: {},
    crypto: { randomUUID: () => "req-1" },
  });
  const src = fs.readFileSync(path.join(root, "renderer/reader-attachment-save-list.js"), "utf8");
  vm.runInContext(src, ctx, { filename: "reader-attachment-save-list.js" });

  const api = ctx.window.morrowAttachmentSaveList.mount({
    call: async (ch, payload) => {
      calls.push({ ch, payload });
      if (ch === "mail:attachmentSaveList" && payload.action === "add") {
        items = [...items, { id: payload.attachmentId, filename: payload.filename, from: "a@b.test", subject: "Subj", date: "2026-12-22" }];
        return { items };
      }
      if (ch === "mail:attachmentSaveList" && payload.action === "clear") {
        items = [];
        return { items };
      }
      if (ch === "mail:attachmentSaveList" && payload.action === "prepare") {
        return { reviewId: "rev-1", directory: "/tmp/out", files: items };
      }
      if (ch === "mail:attachmentSaveList" && payload.action === "revise") {
        return { ok: true };
      }
      if (ch === "mail:attachmentSaveList" && payload.action === "retry") {
        items = [{ id: "att3", filename: "c.pdf", from: "a@b.test", subject: "Subj", date: "2026-12-22" }];
        return { items };
      }
      if (ch === "mail:attachmentSaveList" && payload.action === "save") {
        return await new Promise(resolve => { releaseSave = resolve; });
      }
      return { ok: true };
    },
    notify() {},
    formatDate: d => d,
  });

  await api.add({ id: "m1", accountId: "a1", folderId: "INBOX", bodyEpoch: 1 }, { id: "att1", filename: "a.pdf" });
  await api.add({ id: "m2", accountId: "a1", folderId: "INBOX", bodyEpoch: 1 }, { id: "att2", filename: "b.pdf" });
  assert.equal(opener.textContent, "Save list (2)");
  assert.equal(opener.hidden, false);

  // 1. Escape on selection list must NOT clear items and must restore focus to opener.
  opener.click();
  assert.equal(dialog.open, true);
  const esc = { type: "cancel", defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
  dialog.dispatchEvent(esc);
  await flush();
  assert.equal(esc.defaultPrevented, true);
  assert.equal(dialog.open, false, "Escape closes save list dialog");
  assert.equal(calls.filter(c => c.payload?.action === "clear").length, 0, "Escape must NOT call action=clear");
  assert.equal(opener.textContent, "Save list (2)", "Selection count must remain 2 after Escape");
  assert.equal(opener.hidden, false, "Opener button must stay visible after Escape");
  assert.equal(doc.activeElement, opener, "Escape must restore focus to opener button");

  // 2. Continue selecting (back button) must preserve selection and restore focus to opener.
  opener.click();
  assert.equal(dialog.open, true);
  back.click();
  await flush();
  assert.equal(dialog.open, false);
  assert.equal(calls.filter(c => c.payload?.action === "clear").length, 0, "Continue selecting must NOT clear list");
  assert.equal(doc.activeElement, opener, "Continue selecting must restore focus to opener");

  // 3. Explicit Dismiss list (close button) still clears selection and focuses #reader.
  opener.click();
  close.click();
  await flush();
  assert.equal(calls.filter(c => c.payload?.action === "clear").length, 1, "Dismiss list button must call action=clear");
  assert.equal(opener.hidden, true);
  assert.equal(doc.activeElement, reader, "Dismiss list focuses #reader when opener is hidden");

  // 4. During active save, Escape cancels remaining saves; once results appear, Escape closes cleanly.
  await api.add({ id: "m3", accountId: "a1", folderId: "INBOX", bodyEpoch: 1 }, { id: "att3", filename: "c.pdf" });
  opener.click();
  next.click(); // prepare
  await flush();
  next.click(); // save
  await flush();
  const escDuringSave = { type: "cancel", defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
  dialog.dispatchEvent(escDuringSave);
  await flush();
  assert.equal(dialog.open, true, "Escape while saving keeps dialog open");
  assert.equal(calls.filter(c => c.ch === "mail:cancelAttachmentRequest").length, 1);
  releaseSave({ files: [{ id: "att3", filename: "c.pdf", status: "cancelled", from: "a@b.test", subject: "Subj", date: "2026-12-22" }] });
  await flush();
  const escOnResults = { type: "cancel", defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
  dialog.dispatchEvent(escOnResults);
  await flush();
  assert.equal(dialog.open, false, "Escape on completed results closes dialog cleanly");

  // 5. In review state, Escape must call action=revise, clear review, and preserve selection.
  await api.add({ id: "m4", accountId: "a1", folderId: "INBOX", bodyEpoch: 1 }, { id: "att4", filename: "d.pdf" });
  opener.click();
  next.click(); // prepare -> enters review state
  await flush();
  assert.equal(next.textContent, "Save selected files", "Dialog must enter review state after prepare");
  const clearBeforeReviewEsc = calls.filter(c => c.payload?.action === "clear").length;
  const reviseBeforeReviewEsc = calls.filter(c => c.payload?.action === "revise").length;
  const escOnReview = { type: "cancel", defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
  dialog.dispatchEvent(escOnReview);
  await flush();
  assert.equal(dialog.open, false, "Escape in review state closes dialog");
  assert.equal(calls.filter(c => c.payload?.action === "revise").length, reviseBeforeReviewEsc + 1, "Escape in review state must call action=revise");
  assert.equal(calls.filter(c => c.payload?.action === "clear").length, clearBeforeReviewEsc, "Escape in review state must preserve selection");
  assert.equal(opener.hidden, false, "Opener stays visible after Escape in review state");
  assert.equal(doc.activeElement, opener, "Escape in review state restores focus to opener");
  opener.click();
  assert.equal(next.textContent, "Choose folder…", "Reopening after Escape in review state must not show stale review state");
  close.click();
  await flush();

  // 6. In retrying state, Escape must call dismiss() (action=clear), not closePreservingSelection().
  await api.add({ id: "m5", accountId: "a1", folderId: "INBOX", bodyEpoch: 1 }, { id: "att5", filename: "e.pdf" });
  opener.click();
  next.click(); // prepare
  await flush();
  next.click(); // save
  await flush();
  releaseSave({ files: [{ id: "att5", filename: "e.pdf", status: "write-failed", retryable: true, from: "a@b.test", subject: "Subj", date: "2026-12-22" }] });
  await flush();
  next.click(); // retry -> enters retrying state
  await flush();
  const clearBeforeRetryEsc = calls.filter(c => c.payload?.action === "clear").length;
  const escOnRetrying = { type: "cancel", defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
  dialog.dispatchEvent(escOnRetrying);
  await flush();
  assert.equal(dialog.open, false, "Escape in retrying state closes dialog");
  assert.equal(calls.filter(c => c.payload?.action === "clear").length, clearBeforeRetryEsc + 1, "Escape in retrying state must call dismiss (action=clear)");
  assert.equal(opener.hidden, true, "Opener must hide after dismiss from retrying state");
  assert.equal(doc.activeElement, reader, "Dismiss from retrying state focuses #reader");
}

async function testAiSetupDarkThemeAndGuards() {
  const html = fs.readFileSync(path.join(root, "renderer/ai-setup.html"), "utf8").replace(/\r\n/g, "\n");
  assert.match(html, /@media\s*\(prefers-color-scheme:\s*dark\)/, "ai-setup.html must support prefers-color-scheme: dark");
  assert.match(html, /:root\[data-theme="light"\]\s*\{[^}]*color-scheme:\s*light;/s, "ai-setup.html must set color-scheme: light for :root[data-theme=\"light\"]");
  assert.match(html, /:root\[data-theme="dark"\]\s*\{[^}]*color-scheme:\s*dark;/s, "ai-setup.html must set color-scheme: dark for :root[data-theme=\"dark\"]");
  assert.match(html, /a,\s*\n\s*a:visited\s*\{[^}]*color:\s*var\(--accent-ink\)/s, "ai-setup.html must style a and a:visited with --accent-ink");
  assert.match(html, /a:hover\s*\{[^}]*color:\s*var\(--ink\)/s, "ai-setup.html must style a:hover with --ink");
  assert.match(html, /a:focus-visible\s*\{[^}]*outline:\s*2px solid var\(--accent-ink\)/s, "ai-setup.html must style a:focus-visible outline");
  assert.match(html, /input:focus-visible/, "ai-setup.html must style input:focus-visible");
  assert.match(html, /select:focus-visible/, "ai-setup.html must style select:focus-visible");
  assert.match(html, /<datalist\s+id="model-options"/, "ai-setup.html must include <datalist id=\"model-options\">");
  assert.match(html, /id="model"[^>]*list="model-options"/, "model input must bind list=\"model-options\"");
  assert.match(html, /transition:/, "ai-setup.html must keep button transitions");
  assert.match(html, /@media\s*\(prefers-reduced-motion:\s*reduce\)/, "ai-setup.html must keep reduced-motion guard");
  assert.match(html, /:root\[data-reduced-motion="1"\]\s+button/, "ai-setup.html must guard :root[data-reduced-motion=\"1\"] buttons");

  // Check WCAG AA contrast for light and dark tokens in ai-setup.html.
  const lightBlock = html.match(/:root\s*\{([^}]+)\}/);
  const darkBlock = html.match(/:root\[data-theme="dark"\]\s*\{([^}]+)\}/);
  assert.ok(lightBlock && darkBlock, "ai-setup.html must define light and dark CSS custom property blocks");
  const grabVar = (block, name) => {
    const m = block.match(new RegExp(`${name}:\\s*(#[0-9a-f]{6})`, "i"));
    assert.ok(m, `Missing CSS variable ${name}`);
    return m[1];
  };
  const lBg = grabVar(lightBlock[1], "--bg");
  const lPaper = grabVar(lightBlock[1], "--paper");
  const lMuted = grabVar(lightBlock[1], "--muted");
  const lInk = grabVar(lightBlock[1], "--ink");
  const lAccentInk = grabVar(lightBlock[1], "--accent-ink");
  assert.ok(contrastRatio(lMuted, lBg) >= 4.5, `Light --muted on --bg must be >= 4.5:1 (got ${contrastRatio(lMuted, lBg).toFixed(2)})`);
  assert.ok(contrastRatio(lInk, lBg) >= 4.5, "Light --ink on --bg must be >= 4.5:1");
  assert.ok(contrastRatio(lAccentInk, lBg) >= 4.5, `Light --accent-ink link on --bg must be >= 4.5:1 (got ${contrastRatio(lAccentInk, lBg).toFixed(2)})`);
  assert.ok(contrastRatio(lAccentInk, lPaper) >= 4.5, `Light --accent-ink link on --paper must be >= 4.5:1 (got ${contrastRatio(lAccentInk, lPaper).toFixed(2)})`);

  const dBg = grabVar(darkBlock[1], "--bg");
  const dPaper = grabVar(darkBlock[1], "--paper");
  const dMuted = grabVar(darkBlock[1], "--muted");
  const dInk = grabVar(darkBlock[1], "--ink");
  const dAccentInk = grabVar(darkBlock[1], "--accent-ink");
  assert.ok(contrastRatio(dMuted, dBg) >= 4.5, `Dark --muted on --bg must be >= 4.5:1 (got ${contrastRatio(dMuted, dBg).toFixed(2)})`);
  assert.ok(contrastRatio(dMuted, dPaper) >= 4.5, `Dark --muted on --paper must be >= 4.5:1 (got ${contrastRatio(dMuted, dPaper).toFixed(2)})`);
  assert.ok(contrastRatio(dInk, dBg) >= 4.5, "Dark --ink on --bg must be >= 4.5:1");
  assert.ok(contrastRatio(dAccentInk, dBg) >= 4.5, `Dark --accent-ink link on --bg must be >= 4.5:1 (got ${contrastRatio(dAccentInk, dBg).toFixed(2)})`);
  assert.ok(contrastRatio(dAccentInk, dPaper) >= 4.5, `Dark --accent-ink link on --paper must be >= 4.5:1 (got ${contrastRatio(dAccentInk, dPaper).toFixed(2)})`);

  // Runtime test for fetch/test re-entrancy guard + datalist population.
  const { doc, makeEl } = createFakeDom();
  const statusNode = makeEl("div", "status");
  const baseUrl = makeEl("input", "baseUrl");
  const model = makeEl("input", "model");
  const modelOptions = makeEl("datalist", "model-options");
  const apiKey = makeEl("input", "apiKey");
  makeEl("div", "ai-account-settings");
  makeEl("div", "ai-data-settings");
  makeEl("div", "api-fields");
  const saveBtn = makeEl("button", "save");
  const fetchBtn = makeEl("button", "fetch");
  const testBtn = makeEl("button", "test");
  doc.body.append(statusNode, baseUrl, model, modelOptions, apiKey, saveBtn, fetchBtn, testBtn);

  let listCalls = 0, testCalls = 0;
  let resolveList, resolveTest;
  const bridge = {
    get: async () => ({ baseUrl: "https://api.example/v1", model: "m-1", hasKey: true, keyHint: "••••1234", authMode: "api_key" }),
    save: async input => ({ ...input, hasKey: true, keyHint: "••••1234" }),
    listModels: () => { listCalls++; return new Promise(r => { resolveList = r; }); },
    test: () => { testCalls++; return new Promise(r => { resolveTest = r; }); },
    chatgptStatus: async () => ({}), chatgptStart: async () => ({}), chatgptCallback: async () => ({}),
    chatgptCancel: async () => ({}), chatgptSignOut: async () => ({}), chatgptSelect: async () => ({}),
    chatgptPreferences: async () => ({}), chatgptResumeUsage: async () => ({}),
    consentStatus: async () => ({}), consentGrant: async () => ({}), consentRevoke: async () => ({}),
  };
  const store = new Map([
    ["morrow.lookSync", JSON.stringify({ theme: "dark", accent: "#193C34", t: 1000 })],
    ["morrow.reducedMotion", "1"],
  ]);
  const winListeners = new Map();
  doc.documentElement = { dataset: {} };
  const win = {
    aiSetup: bridge,
    localStorage: {
      getItem: key => (store.has(key) ? store.get(key) : null),
      setItem: (key, val) => { store.set(key, String(val)); },
      removeItem: key => { store.delete(key); },
    },
    morrowChatgptSettings: {
      mount: () => ({
        draft: () => ({ authMode: "api_key", chatgptModel: "" }),
        context: () => "ctx-1",
        accountId: () => "",
        load: async () => {},
        setConnectionState() {},
        refreshConsent() {},
        fetchModels: async () => 0,
        dispose() {},
      }),
      connectionSaveInput: input => input,
    },
    addEventListener(type, fn) {
      if (!winListeners.has(type)) winListeners.set(type, new Set());
      winListeners.get(type).add(fn);
    },
    removeEventListener(type, fn) {
      winListeners.get(type)?.delete(fn);
    },
    dispatchEvent(ev) {
      for (const fn of [...(winListeners.get(ev.type) || [])]) fn(ev);
    },
  };
  const ctx = vm.createContext({ document: doc, window: win });
  vm.runInContext(fs.readFileSync(path.join(root, "renderer/ai-setup.js"), "utf8"), ctx, { filename: "ai-setup.js" });
  await flush();

  // Persisted theme & reduced-motion boot sync, live storage/focus sync, and pagehide detachment.
  assert.equal(doc.documentElement.dataset.theme, "dark", "ai-setup.js must sync data-theme on boot from morrow.lookSync");
  assert.equal(doc.documentElement.dataset.reducedMotion, "1", "ai-setup.js must sync data-reduced-motion on boot from morrow.reducedMotion");
  const lightLook = JSON.stringify({ theme: "light", accent: "#193C34", t: 2000 });
  store.set("morrow.lookSync", lightLook);
  win.dispatchEvent({ type: "storage", key: "morrow.lookSync", newValue: lightLook });
  store.set("morrow.reducedMotion", "0");
  win.dispatchEvent({ type: "storage", key: "morrow.reducedMotion", newValue: "0" });
  assert.equal(doc.documentElement.dataset.theme, "light", "storage event must switch ai-setup data-theme to light");
  assert.equal(doc.documentElement.dataset.reducedMotion, undefined, "storage event=0 must clear ai-setup data-reduced-motion");
  store.set("morrow.lookSync", JSON.stringify({ theme: "dark", reducedMotion: true, t: 3000 }));
  store.delete("morrow.reducedMotion");
  win.dispatchEvent({ type: "focus" });
  assert.equal(doc.documentElement.dataset.theme, "dark", "focus event must re-sync theme from storage");
  assert.equal(doc.documentElement.dataset.reducedMotion, "1", "focus event must re-sync reducedMotion from morrow.lookSync");

  // Double-click Fetch models while in-flight -> only 1 call, disabled + aria-busy.
  const fetchP1 = fetchBtn.onclick();
  assert.equal(fetchBtn.disabled, true, "#fetch must be disabled while fetching");
  assert.equal(fetchBtn.getAttribute("aria-busy"), "true", "#fetch must set aria-busy=\"true\" while fetching");
  const fetchP2 = fetchBtn.onclick();
  assert.equal(listCalls, 1, "Double-clicking #fetch must not trigger duplicate listModels calls");

  const thirtyModels = Array.from({ length: 30 }, (_, i) => `model-${i + 1}`);
  resolveList({ ok: true, models: thirtyModels });
  await Promise.all([fetchP1, fetchP2]);
  assert.equal(fetchBtn.disabled, false, "#fetch must re-enable after fetch completes");
  assert.equal(fetchBtn.getAttribute("aria-busy"), null, "#fetch must clear aria-busy after fetch completes");
  assert.equal(modelOptions.children.length, 30, "#model-options datalist must contain all 30 models");
  assert.equal(modelOptions.children[0].value, "model-1");
  assert.equal(modelOptions.children[29].value, "model-30");
  assert.ok(statusNode.textContent.includes("30"), "#status must summarize fetched model count");
  assert.ok(statusNode.textContent.length <= 100, `#status must stay concise (got ${statusNode.textContent.length} chars)`);
  assert.ok(!statusNode.textContent.includes("model-15"), "#status must not dump full model list into aria-live");

  // Double-click Test connection while in-flight -> only 1 call, disabled + aria-busy.
  const testP1 = testBtn.onclick();
  assert.equal(testBtn.disabled, true, "#test must be disabled while testing");
  assert.equal(testBtn.getAttribute("aria-busy"), "true", "#test must set aria-busy=\"true\" while testing");
  const testP2 = testBtn.onclick();
  assert.equal(testCalls, 1, "Double-clicking #test must not trigger duplicate test calls");
  resolveTest({ ok: true, preview: "OK" });
  await Promise.all([testP1, testP2]);
  assert.equal(testBtn.disabled, false, "#test must re-enable after test completes");
  assert.equal(testBtn.getAttribute("aria-busy"), null, "#test must clear aria-busy after test completes");
  assert.equal(statusNode.textContent, "Connected. OK");

  // pagehide must detach storage/focus listeners cleanly.
  win.dispatchEvent({ type: "pagehide" });
  const postHideLook = JSON.stringify({ theme: "light", t: 4000 });
  store.set("morrow.lookSync", postHideLook);
  win.dispatchEvent({ type: "storage", key: "morrow.lookSync", newValue: postHideLook });
  assert.equal(doc.documentElement.dataset.theme, "dark", "pagehide must detach storage listener in ai-setup.js");
}

async function testReceiptPdfPreviewFeedbackAndRetry() {
  const css = fs.readFileSync(path.join(root, "renderer/receipt-pdf-preview.css"), "utf8").replace(/\r\n/g, "\n");
  assert.match(css, /button:focus-visible/, "receipt-pdf-preview.css must style button:focus-visible");
  assert.match(css, /input:focus-visible/, "receipt-pdf-preview.css must style input:focus-visible");
  assert.match(css, /#stage:focus-visible/, "receipt-pdf-preview.css must style #stage:focus-visible");
  assert.match(css, /AccentColor/, "receipt-pdf-preview.css must use AccentColor for focus outline");
  assert.match(css, /CanvasText/, "receipt-pdf-preview.css must include CanvasText fallback for focus outline");

  const { doc, makeEl } = createFakeDom();
  const actions = makeEl("div");
  const cancel = makeEl("button", "cancel");
  const save = makeEl("button", "save");
  save.disabled = true;
  actions.append(cancel, save);
  const status = makeEl("p", "status");
  const stage = makeEl("main", "stage");
  const stageBusy = makeEl("div", "stage-busy");
  const pages = makeEl("div", "pages");
  doc.body.append(actions, status, stage, stageBusy, pages);

  let bytesAttempt = 0;
  let resolveSave;
  const win = {
    receiptPdf: {
      bytes: async () => {
        bytesAttempt++;
        if (bytesAttempt === 1) throw new Error("transient failure");
        return new Uint8Array([37, 80, 68, 70]);
      },
      ready: async () => true,
      save: () => new Promise(r => { resolveSave = r; }),
      cancel: async () => {},
    },
    morrowPdf: {
      render: async ({ onFirstPage }) => { onFirstPage(); },
    },
    addEventListener() {},
  };

  const ctx = vm.createContext({ document: doc, window: win, AbortController });
  vm.runInContext(fs.readFileSync(path.join(root, "renderer/receipt-pdf-preview.js"), "utf8"), ctx, { filename: "receipt-pdf-preview.js" });
  await flush();

  // First render failed -> Retry button visible, Save still disabled.
  const retry = doc.getElementById("retry");
  assert.ok(retry, "Render failure must present a Retry button");
  assert.equal(retry.hidden, false, "Retry button must be visible on failure");
  assert.equal(save.disabled, true, "Save button must stay disabled on render failure");

  // Click Retry -> succeeds, Retry hides, Save enables.
  retry.click();
  await flush();
  assert.equal(bytesAttempt, 2, "Clicking Retry must re-invoke api.bytes()");
  assert.equal(retry.hidden, true, "Retry button must hide after successful render");
  assert.equal(save.disabled, false, "Save button must enable after successful render");
  assert.equal(status.textContent, "");

  // Save in-flight -> Saving PDF… + aria-busy; resolves { ok: true } -> PDF saved.
  save.click();
  assert.equal(save.disabled, true);
  assert.equal(save.getAttribute("aria-busy"), "true");
  assert.equal(status.textContent, "Saving PDF…");
  resolveSave({ ok: true });
  await flush();
  assert.equal(status.textContent, "PDF saved.");
  assert.equal(save.getAttribute("aria-busy"), null);
  assert.equal(save.disabled, false);

  // Save cancelled -> clears status.
  save.click();
  resolveSave({ cancelled: true });
  await flush();
  assert.equal(status.textContent, "");

  // Save error -> shows error.
  save.click();
  resolveSave({ error: "Disk full" });
  await flush();
  assert.equal(status.textContent, "Disk full");
}

async function testReceiptPdfOneShotBytesRetry() {
  const { doc, makeEl } = createFakeDom();
  const actions = makeEl("div");
  const cancel = makeEl("button", "cancel");
  const save = makeEl("button", "save");
  save.disabled = true;
  actions.append(cancel, save);
  const status = makeEl("p", "status");
  const stage = makeEl("main", "stage");
  const stageBusy = makeEl("div", "stage-busy");
  const pages = makeEl("div", "pages");
  doc.body.append(actions, status, stage, stageBusy, pages);

  let bytesCalls = 0;
  let renderCalls = 0;
  const win = {
    receiptPdf: {
      bytes: async () => {
        bytesCalls++;
        // One-shot channel: only the first call returns PDF bytes; subsequent calls return null.
        if (bytesCalls === 1) return new Uint8Array([37, 80, 68, 70]);
        return null;
      },
      ready: async () => true,
      save: async () => ({ ok: true }),
      cancel: async () => {},
    },
    morrowPdf: {
      render: async ({ data, onFirstPage }) => {
        renderCalls++;
        assert.deepEqual(Array.from(data), [37, 80, 68, 70], "Each render attempt must receive intact PDF bytes");
        if (renderCalls === 1) {
          // Simulate worker consuming/mutating the passed buffer on first attempt.
          data.fill(0);
          throw new Error("render transient failure");
        }
        onFirstPage();
      },
    },
    addEventListener() {},
  };

  const ctx = vm.createContext({ document: doc, window: win, AbortController });
  vm.runInContext(fs.readFileSync(path.join(root, "renderer/receipt-pdf-preview.js"), "utf8"), ctx, { filename: "receipt-pdf-preview.js" });
  await flush();

  const retry = doc.getElementById("retry");
  assert.ok(retry && !retry.hidden, "Render failure must show Retry button");
  assert.equal(bytesCalls, 1, "Initial render fetches one-shot bytes once");
  assert.equal(renderCalls, 1);
  assert.equal(save.disabled, true);

  // Retry must reuse cached bytes (sliced) without re-calling one-shot api.bytes().
  retry.click();
  await flush();
  assert.equal(bytesCalls, 1, "Retry must NOT re-invoke one-shot api.bytes() once bytes are cached");
  assert.equal(renderCalls, 2, "Retry must re-run morrowPdf.render()");
  assert.equal(retry.hidden, true, "Retry button must hide after successful retry");
  assert.equal(save.disabled, false, "Save button must enable after successful retry");
  assert.equal(status.textContent, "");
}

(async () => {
  await testSaveListEscapeAndFocus();
  await testAiSetupDarkThemeAndGuards();
  await testReceiptPdfPreviewFeedbackAndRetry();
  await testReceiptPdfOneShotBytesRetry();
  console.log("uiux-w1-subwindows-ok: F-03 save-list Esc/focus/review/retrying, F-10 ai-setup dark/guards/datalist, F-11 receipt-pdf focus/save-feedback/one-shot-retry");
})().catch(err => {
  console.error(err);
  process.exit(1);
});
