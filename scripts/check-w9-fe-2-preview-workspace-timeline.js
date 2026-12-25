"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function makeImagePreviewDom() {
  const dom = new JSDOM(`<!doctype html><dialog id="d" open>
    <div class="image-preview-controls">
      <button data-image-previous></button>
      <button data-image-next></button>
      <p data-image-count></p>
      <output data-image-zoom></output>
      <button data-image-zoom-in></button>
      <button data-image-zoom-out></button>
      <button data-image-actual></button>
      <button data-image-fit></button>
    </div>
    <div id="attachment-preview-stage" tabindex="0">
      <img id="attachment-preview-image" />
    </div>
  </dialog>`);
  const { window } = dom;
  const dialog = window.document.getElementById("d");
  const stage = window.document.getElementById("attachment-preview-stage");
  const image = window.document.getElementById("attachment-preview-image");
  let naturalWidth = 2000;
  let naturalHeight = 1500;
  const captures = new Set();
  Object.defineProperties(stage, {
    clientWidth: { configurable: true, value: 400 },
    clientHeight: { configurable: true, value: 300 },
    scrollWidth: { configurable: true, get: () => Math.max(400, parseFloat(image.style.width) || 0) },
    scrollHeight: { configurable: true, get: () => Math.max(300, parseFloat(image.style.height) || 0) },
  });
  Object.defineProperties(image, {
    naturalWidth: { configurable: true, get: () => naturalWidth, set: (v) => { naturalWidth = v; } },
    naturalHeight: { configurable: true, get: () => naturalHeight, set: (v) => { naturalHeight = v; } },
  });
  image.hasPointerCapture = (id) => captures.has(id);
  image.setPointerCapture = (id) => captures.add(id);
  image.releasePointerCapture = (id) => captures.delete(id);
  image.getBoundingClientRect = () => ({ left: 0, top: 0, width: parseFloat(image.style.width) || 400, height: parseFloat(image.style.height) || 300 });
  stage.getBoundingClientRect = () => ({ left: 0, top: 0, width: 400, height: 300 });
  window.devicePixelRatio = 1;
  window.ResizeObserver = class { observe() {} disconnect() {} };
  const code = fs.readFileSync(path.join(root, "renderer/image-preview.js"), "utf8");
  vm.runInNewContext(code, { window, document: window.document, ResizeObserver: window.ResizeObserver, Math, JSON, Object, String });
  const selected = [];
  const preview = window.morrowImagePreview.create(dialog, () => "image", (_email, file) => selected.push(file.id));
  return { window, dialog, stage, image, preview, selected };
}

function checkImagePreview() {
  const { window, dialog, stage, image, preview, selected } = makeImagePreviewDom();
  const email = {
    accountId: "a1", id: "m1", folderId: "f1", bodyEpoch: 1,
    attachments: [{ id: "img1", filename: "a.png" }, { id: "img2", filename: "b.png" }],
  };
  const zoomOut = dialog.querySelector("[data-image-zoom-out]");
  const fit = dialog.querySelector("[data-image-fit]");

  // 1a. Drag sets suppressDblClick, then later pointerdown resets it so legitimate dblclick toggles back to fit.
  preview.show(email, email.attachments[0], () => email);
  preview.ready();
  dialog.querySelector("[data-image-actual]").click();
  assert.equal(fit.getAttribute("aria-pressed"), "false");
  assert.ok(stage.classList.contains("can-pan-image"));

  const mkPtr = (type, x, y) => Object.assign(new window.Event(type, { bubbles: true }), {
    button: 0, pointerType: "mouse", pointerId: 1, clientX: x, clientY: y,
  });
  image.dispatchEvent(mkPtr("pointerdown", 10, 10));
  image.dispatchEvent(mkPtr("pointermove", 40, 40));
  image.dispatchEvent(mkPtr("pointerup", 40, 40));
  // Legitimate double-click after a drag even if pointerdown happens after can-pan-image becomes false (no endDrag).
  stage.classList.remove("can-pan-image");
  image.dispatchEvent(mkPtr("pointerdown", 40, 40));
  image.dispatchEvent(mkPtr("pointerup", 40, 40));
  image.dispatchEvent(new window.MouseEvent("dblclick", { bubbles: true }));
  assert.equal(fit.getAttribute("aria-pressed"), "true", "legitimate dblclick after drag must toggle back to Fit");

  // Spurious dblclick immediately after drag (no intervening pointerdown) must still be suppressed.
  dialog.querySelector("[data-image-actual]").click();
  assert.equal(fit.getAttribute("aria-pressed"), "false");
  image.dispatchEvent(mkPtr("pointerdown", 10, 10));
  image.dispatchEvent(mkPtr("pointermove", 40, 40));
  image.dispatchEvent(mkPtr("pointerup", 40, 40));
  image.dispatchEvent(new window.MouseEvent("dblclick", { bubbles: true }));
  assert.equal(fit.getAttribute("aria-pressed"), "false", "spurious dblclick immediately after drag stays suppressed");

  // 1b. Zoom out at ZOOM_MIN in Fit mode must NOT switch to manual mode, preserving Left/Right browsing.
  image.naturalWidth = 100000;
  image.naturalHeight = 100000;
  preview.show(email, email.attachments[0], () => email);
  preview.ready();
  assert.equal(fit.getAttribute("aria-pressed"), "true");
  assert.equal(zoomOut.getAttribute("aria-disabled"), "true");
  zoomOut.click();
  assert.equal(fit.getAttribute("aria-pressed"), "true", "zoomOut at ZOOM_MIN must stay in Fit mode");
  stage.dispatchEvent(new window.KeyboardEvent("keydown", { key: "-", bubbles: true, cancelable: true }));
  assert.equal(fit.getAttribute("aria-pressed"), "true", "'-' key at ZOOM_MIN must stay in Fit mode");
  stage.dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true, cancelable: true }));
  assert.deepEqual(selected, ["img2"], "ArrowRight must still browse images in Fit mode after ZOOM_MIN no-op");
}

async function checkPdfPreview() {
  const dom = new JSDOM(`<!doctype html><div id="wrap"><button id="other-control" type="button">Other</button><div id="stage" tabindex="0"><div id="pages"></div></div></div>`, {
    url: "file:///synthetic/renderer/index.html",
  });
  const { window } = dom;
  window.HTMLCanvasElement.prototype.getContext = () => ({});
  const otherControl = window.document.getElementById("other-control");
  const stage = window.document.getElementById("stage");
  const pages = window.document.getElementById("pages");
  let clientWidth = 880;
  Object.defineProperty(pages, "clientWidth", { configurable: true, get: () => clientWidth });
  const raw = fs.readFileSync(path.join(root, "renderer/pdf-preview.js"), "utf8")
    .replace(/\r\n/g, "\n").replace(/^import .*;\n/gm, "");
  let failPaint = false;
  let paintCount = 0;
  let holdPaint = null;
  let abortRemoveCount = 0;
  const resizes = [];
  class ResizeObserver {
    constructor(cb) { this.cb = cb; resizes.push(this); }
    observe() {}
    disconnect() { this.disconnected = true; }
  }
  class IntersectionObserver {
    observe() {}
    disconnect() {}
  }
  const getDocument = () => ({
    destroy: () => Promise.resolve(),
    promise: Promise.resolve({
      numPages: 1,
      async getPage() {
        return {
          getViewport: ({ scale }) => ({ width: 595 * scale, height: 842 * scale }),
          getTextContent: () => Promise.resolve({ items: [{ str: "Hello", hasEOL: true }] }),
          render() {
            paintCount++;
            if (holdPaint) return { promise: holdPaint.promise, cancel() {} };
            return { promise: failPaint ? Promise.reject(new Error("boom")) : Promise.resolve(), cancel() {} };
          },
          cleanup() {},
        };
      },
    }),
  });
  const ctx = vm.createContext({
    window, document: window.document, console, URL, Uint8Array, ArrayBuffer, AbortController, AbortSignal,
    setTimeout, clearTimeout, performance, getComputedStyle: () => ({ paddingLeft: "0", paddingRight: "0" }),
    requestAnimationFrame: (cb) => setTimeout(cb, 0), cancelAnimationFrame: clearTimeout,
    IntersectionObserver, ResizeObserver, getDocument, PDFWorker: class {}, WorkerMessageHandler: {},
  });
  vm.runInContext(raw, ctx, { filename: "pdf-preview.js" });
  const controller = new AbortController();
  const origRemove = controller.signal.removeEventListener.bind(controller.signal);
  controller.signal.removeEventListener = (type, fn, opts) => {
    if (type === "abort") abortRemoveCount++;
    return origRemove(type, fn, opts);
  };
  await window.morrowPdf.render({ data: Uint8Array.of(1), pages, stage, signal: controller.signal });
  assert.equal(paintCount, 1);

  // 2a. <2px resize skipped; rapid resizes debounced (~120ms).
  clientWidth = 881;
  resizes[0].cb();
  await sleep(160);
  assert.equal(paintCount, 1, "<2px width diff must not repaint");

  clientWidth = 760; resizes[0].cb();
  clientWidth = 720; resizes[0].cb();
  clientWidth = 700; resizes[0].cb();
  assert.equal(paintCount, 1, "resize must be debounced");
  await sleep(160);
  assert.equal(paintCount, 2, "debounced resize should coalesce into 1 repaint");

  // 2b. showSlotError Retry disables button, updates status while retrying, and preserves focus across Chromium disabled focus fixup.
  failPaint = true;
  clientWidth = 600;
  resizes[0].cb();
  await sleep(160);
  const note = pages.querySelector(".attachment-preview-page-error");
  assert.ok(note, "error note shown");
  const retry = note.querySelector("button");
  assert.ok(retry && !retry.disabled);
  const firstText = note.textContent;

  // Emulate Chromium/Electron HTML focus fixup: disabling the focused button drops focus to document.body.
  const disabledDesc = Object.getOwnPropertyDescriptor(window.HTMLButtonElement.prototype, "disabled");
  const attachFocusFixup = (btn) => {
    Object.defineProperty(btn, "disabled", {
      configurable: true,
      get() { return disabledDesc.get.call(this); },
      set(val) {
        if (val && window.document.activeElement === this) {
          this.blur();
        }
        disabledDesc.set.call(this, val);
      },
    });
  };
  attachFocusFixup(retry);

  // 2b-i. Second failure after disabled focus fixup restores focus to Retry button.
  let rejectRetry;
  holdPaint = { promise: new Promise((_res, rej) => { rejectRetry = rej; }) };
  retry.focus();
  assert.equal(window.document.activeElement, retry, "Retry focused before click");
  retry.click();
  assert.equal(retry.disabled, true, "Retry button must be disabled while retrying");
  assert.equal(window.document.activeElement, window.document.body, "simulated Chromium focus fixup moves focus to body");
  assert.notEqual(note.textContent, firstText, "status text must update while retrying");
  const retryingText = note.textContent;
  await sleep(10);
  holdPaint = null;
  rejectRetry(new Error("boom-2"));
  await sleep(30);
  assert.equal(retry.disabled, false, "Retry button must re-enable after 2nd failure");
  assert.equal(window.document.activeElement, retry, "focus must return to Retry button after 2nd failure");
  assert.notEqual(note.textContent, retryingText, "status text must update on 2nd failure");
  assert.notEqual(note.textContent, firstText, "2nd failure status must provide fresh SR feedback");

  // 2b-ii. If user moves focus to another control while Retry is in flight, do not steal focus on failure.
  let rejectRetry2;
  holdPaint = { promise: new Promise((_res, rej) => { rejectRetry2 = rej; }) };
  retry.focus();
  retry.click();
  assert.equal(retry.disabled, true);
  otherControl.focus();
  assert.equal(window.document.activeElement, otherControl);
  await sleep(10);
  holdPaint = null;
  rejectRetry2(new Error("boom-3"));
  await sleep(30);
  assert.equal(retry.disabled, false);
  assert.equal(window.document.activeElement, otherControl, "must not steal focus when user moved to another control (failure)");

  // 2b-iii. Successful Retry after disabled focus fixup moves focus to stage.
  failPaint = false;
  let resolveRetry;
  holdPaint = { promise: new Promise((res) => { resolveRetry = res; }) };
  retry.focus();
  retry.click();
  assert.equal(retry.disabled, true);
  assert.equal(window.document.activeElement, window.document.body);
  await sleep(10);
  holdPaint = null;
  resolveRetry();
  await sleep(30);
  assert.equal(pages.querySelector(".attachment-preview-page-error"), null, "error note removed on success");
  assert.equal(window.document.activeElement, stage, "successful Retry must restore focus to stage even after Chromium focus fixup");

  // 2b-iv. Successful Retry must not steal focus if user moved focus to another control while in flight.
  failPaint = true;
  clientWidth = 560;
  resizes[0].cb();
  await sleep(160);
  const note2 = pages.querySelector(".attachment-preview-page-error");
  const retry2 = note2.querySelector("button");
  attachFocusFixup(retry2);
  failPaint = false;
  let resolveRetry2;
  holdPaint = { promise: new Promise((res) => { resolveRetry2 = res; }) };
  retry2.focus();
  retry2.click();
  otherControl.focus();
  await sleep(10);
  holdPaint = null;
  resolveRetry2();
  await sleep(30);
  assert.equal(pages.querySelector(".attachment-preview-page-error"), null);
  assert.equal(window.document.activeElement, otherControl, "must not steal focus when user moved to another control (success)");

  // Pending resize timer cleared on shutdown + abort listener removed.
  clientWidth = 500;
  resizes[0].cb();
  const countBeforeAbort = paintCount;
  controller.abort();
  await sleep(160);
  assert.equal(paintCount, countBeforeAbort, "pending resize timer must be cleared on shutdown");
  assert.ok(abortRemoveCount >= 1, "shutdown must remove abort listener from signal");
}

function checkAgentWorkspace() {
  const dom = new JSDOM(`<!doctype html><div id="agent-panel"><div id="agent-sections"><article id="row"><button id="inner-btn" type="button">Open</button></article></div></div>`);
  const { window } = dom;
  const { document } = window;
  const host = document.getElementById("agent-panel");
  const sections = document.getElementById("agent-sections");
  const row = document.getElementById("row");
  const innerBtn = document.getElementById("inner-btn");
  const ws = require(path.join(root, "renderer/agent-workspace.js"));

  // 3a. Non-bubbling scroll on child #agent-sections closes row menu via capture listener on host.
  ws.openRowMenu(document, row, [{ label: "Archive", onSelect() {} }]);
  assert.ok(document.querySelector(".agent-row-menu"), "menu opened");
  sections.dispatchEvent(new window.Event("scroll", { bubbles: false }));
  assert.equal(document.querySelector(".agent-row-menu"), null, "child scroll must close row menu via capture");

  // 3b. Pointerdown on row then drag-off pointerup outside row must NOT swallow next keyboard click.
  let innerClicks = 0;
  innerBtn.addEventListener("click", () => { innerClicks++; });
  ws.openRowMenu(document, row, [{ label: "Archive", onSelect() {} }]);
  row.dispatchEvent(new window.Event("pointerdown", { bubbles: true }));
  assert.equal(document.querySelector(".agent-row-menu"), null, "pointerdown on row closes menu");
  host.dispatchEvent(new window.Event("pointerup", { bubbles: true }));
  innerBtn.dispatchEvent(new window.Event("click", { bubbles: true, cancelable: true }));
  assert.equal(innerClicks, 1, "drag-off pointerup must clean up onSuppressClick so next click is not swallowed");

  // Keydown cleanup also prevents swallowed click if pointerup was missed.
  ws.openRowMenu(document, row, [{ label: "Archive", onSelect() {} }]);
  row.dispatchEvent(new window.Event("pointerdown", { bubbles: true }));
  document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  innerBtn.dispatchEvent(new window.Event("click", { bubbles: true, cancelable: true }));
  assert.equal(innerClicks, 2, "keydown must clean up onSuppressClick");

  // Normal same-row click (pointerdown -> pointerup on row -> click on row) is still suppressed.
  ws.openRowMenu(document, row, [{ label: "Archive", onSelect() {} }]);
  row.dispatchEvent(new window.Event("pointerdown", { bubbles: true }));
  row.dispatchEvent(new window.Event("pointerup", { bubbles: true }));
  innerBtn.dispatchEvent(new window.Event("click", { bubbles: true, cancelable: true }));
  assert.equal(innerClicks, 2, "normal same-row click immediately after menu-dismiss pointerdown remains suppressed");
}

async function checkTimeline() {
  const dom = new JSDOM(`<!doctype html><dialog id="timeline-dialog" open>
    <div class="dialog-body">
      <p id="timeline-status"></p>
      <form id="timeline-form">
        <select id="timeline-mode"><option value="thread">Thread</option><option value="case">Case</option></select>
        <p id="timeline-thread-scope"></p><p id="timeline-case-scope"></p>
        <p id="timeline-description"></p><p id="timeline-preview"></p>
        <div id="timeline-processing" hidden><p id="timeline-processing-counts"></p><ul id="timeline-processing-sources"></ul></div>
        <div id="timeline-partial-choice" hidden><input id="timeline-partial" type="checkbox"></div>
        <div id="timeline-case" hidden>
          <input id="timeline-case-title"><input id="timeline-search"><button id="timeline-search-button" type="button"></button>
          <p id="timeline-search-status"></p><div id="timeline-selection"></div><div id="timeline-candidates"></div>
          <button id="timeline-review-case" type="button"></button><input id="timeline-case-confirm" type="checkbox">
        </div>
        <input id="timeline-keywords"><textarea id="timeline-contacts"></textarea>
        <button id="timeline-generate" type="submit"></button><button id="timeline-cancel" type="button" hidden></button>
      </form>
      <div id="timeline-exports" hidden>
        <select id="timeline-format"><option value="md">MD</option></select>
        <input id="timeline-export-confirm" type="checkbox">
        <button id="timeline-export" type="button"></button><button id="timeline-delete" type="button"></button>
      </div>
      <details id="timeline-history"><div id="timeline-saved"></div></details>
      <div id="timeline-result"></div>
      <div id="timeline-source" hidden tabindex="-1"><button id="timeline-source-close" type="button"></button><div id="timeline-source-content"></div></div>
      <button id="timeline-close" type="button"></button>
    </div>
  </dialog>`);
  const { window } = dom;
  const dialog = window.document.getElementById("timeline-dialog");
  dialog.showModal = () => { dialog.open = true; };
  dialog.close = () => { dialog.open = false; };
  const listeners = new Map();
  let checkCalls = 0;
  let listCalls = 0;
  let rows = [{ id: "tl-11111111", generated_at: "2026-12-20T00:00:00Z" }];
  const api = {
    on(ch, fn) { listeners.set(ch, fn); },
    async invoke(ch) {
      if (ch === "timeline:prepare") {
        return {
          success: true,
          data: {
            manifestToken: "tok-1", optionsDigest: "dig-1", allowed: true, accounts: ["a@test"], threads: 1,
            coverage: { selected_message_count: 1, included_message_count: 1, omitted_message_count: 0 },
            limits: { calls: 1, outputTokens: 100, jobMs: 60000, inputBytes: 1000, sourceBytes: 1000 },
          },
        };
      }
      if (ch === "timeline:check") { checkCalls++; return { success: true, data: {} }; }
      if (ch === "timeline:list") { listCalls++; return { success: true, data: rows.slice() }; }
      return { success: true, data: {} };
    },
  };
  const code = fs.readFileSync(path.join(root, "renderer/timeline.js"), "utf8");
  vm.runInNewContext(code, { window, document: window.document, setTimeout, clearTimeout, Date, Intl, Map, Set, JSON, String, Number, Array, Object, Error, Promise, Math, RegExp });
  const tl = window.morrowTimeline.mount({ api, document: window.document });
  await tl.open({ id: "m1", accountId: "a1", subject: "Test", from: "a@test" });
  const savedBtn = window.document.querySelector("#timeline-saved button");
  assert.ok(savedBtn, "saved timeline button rendered");
  savedBtn.focus();
  assert.equal(window.document.activeElement, savedBtn);

  // 4a + 4b: Burst of 5 mail:accountsUpdated events coalesces to 1 IPC round and preserves button/focus when unchanged.
  checkCalls = 0;
  listCalls = 0;
  const emitAccounts = listeners.get("mail:accountsUpdated");
  for (let i = 0; i < 5; i++) emitAccounts();
  await sleep(360);
  assert.equal(checkCalls, 1, "burst of 5 mail:accountsUpdated must coalesce timeline:check to 1 call");
  assert.equal(listCalls, 1, "burst of 5 mail:accountsUpdated must coalesce timeline:list to 1 call");
  assert.equal(window.document.querySelector("#timeline-saved button"), savedBtn, "unchanged savedList must not replace button node");
  assert.equal(window.document.activeElement, savedBtn, "unchanged savedList must preserve keyboard focus");

  // When signature changes, savedList updates the DOM.
  rows = [
    { id: "tl-22222222", generated_at: "2026-12-21T00:00:00Z" },
    { id: "tl-11111111", generated_at: "2026-12-20T00:00:00Z" },
  ];
  emitAccounts();
  await sleep(360);
  assert.equal(window.document.querySelectorAll("#timeline-saved button").length, 2, "changed savedList must update buttons");
}

(async () => {
  checkImagePreview();
  await checkPdfPreview();
  checkAgentWorkspace();
  await checkTimeline();
  console.log("PASS: check-w9-fe-2-preview-workspace-timeline (image-preview, pdf-preview, agent-workspace, timeline)");
})().catch((err) => {
  console.error(err);
  process.exit(1);
});
