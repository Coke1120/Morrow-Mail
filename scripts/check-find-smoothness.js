"use strict";

// Synthetic JSDOM regression & smoothness checks for SF-5 (Compose Find, Reader Find, PDF Find).
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { pathToFileURL } = require("node:url");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function createHighlightPolyfill(win) {
  class Highlight extends Set {
    constructor(...ranges) {
      super(ranges);
    }
  }
  const map = new Map();
  win.Highlight = Highlight;
  win.CSS = {
    highlights: {
      set: (k, v) => map.set(k, v),
      get: k => map.get(k),
      delete: k => map.delete(k),
      has: k => map.has(k),
      clear: () => map.clear(),
    },
  };
  return map;
}

function makeManualRaf(win) {
  let seq = 0;
  const queue = new Map();
  win.requestAnimationFrame = fn => {
    const id = ++seq;
    queue.set(id, fn);
    return id;
  };
  win.cancelAnimationFrame = id => {
    queue.delete(id);
  };
  return {
    pending: () => queue.size,
    flush() {
      const items = [...queue.entries()];
      queue.clear();
      for (const [, fn] of items) fn(0);
      return items.length;
    },
  };
}

function buildLargeHtmlNodes(doc, count, { withStyleTag = false } = {}) {
  const frag = doc.createDocumentFragment();
  if (withStyleTag) {
    const style = doc.createElement("style");
    style.textContent = "span.x { display: none; }";
    frag.appendChild(style);
  }
  const blocks = Math.floor(count / 5);
  for (let i = 0; i < blocks; i++) {
    const p = doc.createElement("p");
    const sp = doc.createElement("span");
    sp.textContent = `Line ${i} alpha `;
    const b = doc.createElement("b");
    b.textContent = i % 10 === 0 ? "needleMatch" : "beta";
    const em = doc.createElement("em");
    em.textContent = " gamma ";
    const a = doc.createElement("a");
    a.href = "https://example.invalid";
    a.textContent = `link${i}`;
    p.append(sp, b, em, a);
    frag.appendChild(p);
  }
  return frag;
}

async function testComposeFind() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <dialog id="compose" open>
      <button type="button" id="compose-find-open" aria-expanded="false"></button>
      <div id="compose-editor" contenteditable="true"></div>
      <section id="compose-find-panel" hidden>
        <input type="search" id="compose-find-query" />
        <button type="button" id="compose-find-previous">Previous</button>
        <button type="button" id="compose-find-next">Next</button>
        <button type="button" id="compose-find-close">Close</button>
        <div id="compose-find-replace-row" hidden>
          <input type="text" id="compose-find-replacement" />
          <button type="button" id="compose-find-replace-next">Replace Next</button>
          <button type="button" id="compose-find-replace-all">Replace All</button>
        </div>
        <p id="compose-find-status"></p>
      </section>
    </dialog>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });
  try {
    const { window } = dom;
    const { document } = window;
    const highlights = createHighlightPolyfill(window);
    const raf = makeManualRaf(window);
    let observerCallbacks = 0;
    const RealMO = window.MutationObserver;
    window.MutationObserver = class extends RealMO {
      constructor(cb) {
        super(records => {
          observerCallbacks++;
          cb(records);
        });
      }
    };
    const editor = document.getElementById("compose-editor");
    editor.appendChild(buildLargeHtmlNodes(document, 5000));
    editor.getBoundingClientRect = () => ({ top: 0, bottom: 500, left: 0, right: 500, width: 500, height: 500 });
    window.Range.prototype.getBoundingClientRect = () => ({ top: 10, bottom: 20, left: 0, right: 50, width: 50, height: 10 });

    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/compose-find.js"), "utf8"), ctx);
    const dialog = document.getElementById("compose");
    const panel = document.getElementById("compose-find-panel");
    const query = document.getElementById("compose-find-query");
    const status = document.getElementById("compose-find-status");
    const nextBtn = document.getElementById("compose-find-next");
    const prevBtn = document.getElementById("compose-find-previous");
    const closeBtn = document.getElementById("compose-find-close");

    let syncCalls = 0;
    window.morrowComposeFind.mount({
      dialog,
      editor,
      available: () => true,
      sync: () => { syncCalls++; },
    });

    // 1. Panel closed: typing & DOM mutations in 5,000-node editor produce 0 MutationObserver callbacks.
    for (let i = 0; i < 20; i++) {
      editor.firstChild.firstChild.textContent = `Draft edit ${i} `;
      editor.dispatchEvent(new window.Event("input", { bubbles: true }));
    }
    await new Promise(r => setTimeout(r, 10));
    assert.equal(observerCallbacks, 0, "closed Compose Find must have 0 MutationObserver callbacks");
    assert.equal(raf.pending(), 0, "closed Compose Find must not schedule refresh frames");

    // 2. Open panel: query matches, then editor input + DOM mutation coalesce into 1 rAF scan.
    document.getElementById("compose-find-open").click();
    assert.equal(panel.hidden, false);
    query.value = "needleMatch";
    query.dispatchEvent(new window.Event("input", { bubbles: true }));
    assert.match(status.textContent, /^1 of 100$/);

    // Trigger both DOM mutation and editor input in one frame -> single coalesced rAF.
    const extra = document.createElement("p");
    extra.textContent = "extra needleMatch";
    editor.appendChild(extra);
    editor.dispatchEvent(new window.Event("input", { bubbles: true }));
    await new Promise(r => setTimeout(r, 5));
    assert.ok(observerCallbacks >= 1, "open Compose Find observes editor mutations");
    assert.equal(raf.pending(), 1, "editor input + MutationObserver coalesce into 1 rAF");
    assert.equal(status.textContent, "1 of 100", "DOM scan deferred until rAF or sync action");

    // Pressing Next before rAF fires synchronously flushes and steps to 2 of 101.
    nextBtn.click();
    assert.equal(raf.pending(), 0, "Next button flushes pending rAF");
    assert.equal(status.textContent, "2 of 101");

    // Another edit + Enter flushes synchronously and steps.
    const extra2 = document.createElement("p");
    extra2.textContent = "another needleMatch";
    editor.appendChild(extra2);
    editor.dispatchEvent(new window.Event("input", { bubbles: true }));
    await new Promise(r => setTimeout(r, 5));
    assert.equal(raf.pending(), 1);
    query.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    assert.equal(raf.pending(), 0, "Enter flushes pending rAF");
    assert.equal(status.textContent, "3 of 102");

    // Previous flushes as well.
    prevBtn.click();
    assert.equal(status.textContent, "2 of 102");

    // Test Replace sync flush (mock execCommand in JSDOM).
    const replacement = document.getElementById("compose-find-replacement");
    replacement.value = "REPLACED";
    document.execCommand = (cmd, _ui, html) => {
      if (cmd === "insertHTML") editor.innerHTML = html;
      return true;
    };
    const extra3 = document.createElement("p");
    extra3.textContent = "tail needleMatch";
    editor.appendChild(extra3);
    editor.dispatchEvent(new window.Event("input", { bubbles: true }));
    await new Promise(r => setTimeout(r, 5));
    assert.equal(raf.pending(), 1);
    document.getElementById("compose-find-replace-next").click();
    assert.equal(raf.pending(), 0, "Replace flushes pending rAF");
    assert.equal(syncCalls, 1);
    assert.match(status.textContent, /^Replaced 1\. \d+ of 102$/);

    // 3. Close panel: observer disconnects again (0 callbacks on subsequent edits).
    closeBtn.click();
    assert.equal(panel.hidden, true);
    assert.equal(highlights.size, 0);
    const beforeClosedEdits = observerCallbacks;
    for (let i = 0; i < 10; i++) {
      editor.firstChild.textContent = `After close ${i}`;
      editor.dispatchEvent(new window.Event("input", { bubbles: true }));
    }
    await new Promise(r => setTimeout(r, 10));
    assert.equal(observerCallbacks, beforeClosedEdits, "closing Compose Find disconnects MutationObserver");
  } finally {
    dom.window.close();
  }
}

async function testReaderFind() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <div id="pane"><div id="controls"></div><div id="body"></div></div>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });
  try {
    const { window } = dom;
    const { document } = window;
    createHighlightPolyfill(window);
    const raf = makeManualRaf(window);
    window.HTMLElement.prototype.scrollIntoView = () => {};
    window.HTMLElement.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
    window.Range.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
    window.Range.prototype.getBoundingClientRect = () => ({ top: 0, bottom: 20, height: 20 });

    let computedStyleCalls = 0;
    const realGetComputedStyle = window.getComputedStyle.bind(window);
    window.getComputedStyle = el => {
      computedStyleCalls++;
      return realGetComputedStyle(el);
    };

    const body = document.getElementById("body");
    body.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
    body.appendChild(buildLargeHtmlNodes(document, 5000));
    // Include Unicode edge cases: Kelvin sign (U+212A), long s (U+017F), dotted I (U+0130), CJK.
    const unicodeP = document.createElement("p");
    unicodeP.textContent = "Kelvin Keyword, long ſearch, İstanbul İabc postIndex, 搜尋測試 needleMatch";
    body.appendChild(unicodeP);

    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/reader-find.js"), "utf8"), ctx);
    const pane = document.getElementById("pane");
    const controls = document.getElementById("controls");
    window.morrowReaderFind.mount(pane, controls, body, () => true);

    const trigger = controls.querySelector("button");
    trigger.click();
    const form = pane.querySelector("form.reader-find");
    const input = form.querySelector('input[type="search"]');
    const status = form.querySelector('[role="status"]');
    const [prevBtn, nextBtn] = form.querySelectorAll("button");

    // 1. Typing 6 chars in one frame coalesces into 1 rAF and skips getComputedStyle on plain inline tags,
    // even when an unrelated <style> exists outside the email body (e.g. in document.head).
    const shellStyle = document.createElement("style");
    shellStyle.textContent = "body { font-family: sans-serif; }";
    document.head.append(shellStyle);
    computedStyleCalls = 0;
    for (const prefix of ["n", "ne", "nee", "need", "needl", "needle"]) {
      input.value = prefix;
      input.dispatchEvent(new window.Event("input", { bubbles: true }));
    }
    assert.equal(raf.pending(), 1, "6 rapid inputs coalesce into 1 rAF");
    assert.equal(status.textContent, "", "no synchronous layout/scan before rAF");
    raf.flush();
    assert.equal(status.textContent, "1 of 101");
    // 1,000 <p> + #body + unicode <p> = 1,002 blocks (4,000 plain inline tags skipped!).
    assert.ok(computedStyleCalls <= 1050, `expected plain inline tags to skip getComputedStyle even with outer <style>, got ${computedStyleCalls}`);

    // 2. Sync flush on Enter / Shift+Enter / Next / Previous.
    input.value = "needleMatch";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    assert.equal(raf.pending(), 1);
    input.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    assert.equal(raf.pending(), 0, "Enter immediately flushes pending search");
    assert.equal(status.textContent, "2 of 101");

    input.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", shiftKey: true, bubbles: true, cancelable: true }));
    assert.equal(status.textContent, "1 of 101");

    nextBtn.click();
    assert.equal(status.textContent, "2 of 101");
    prevBtn.click();
    assert.equal(status.textContent, "1 of 101");

    // 3. Unicode / ASCII edge cases:
    // - Kelvin sign U+212A matches ASCII 'k' under /giu
    input.value = "keyword";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 1");
    // - Long s U+017F matches ASCII 's' under /giu
    input.value = "search";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 1");
    // - Text after U+0130 ('İ') maintains exact UTF-16 index alignment
    input.value = "postindex";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 1");
    assert.equal([...window.CSS.highlights.get("reader-find-current")][0].toString(), "postIndex");
    // - Non-ASCII CJK query uses Unicode /giu fallback
    input.value = "搜尋測試";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 1");

    // 3b. Empty text nodes after a block boundary or whitespace must not flush pendingSpace twice
    const emptyBlock1 = document.createElement("p");
    emptyBlock1.textContent = "EmptyNodeAlpha";
    const emptyBlock2 = document.createElement("p");
    emptyBlock2.textContent = "EmptyNodeBeta";
    const emptyInline = document.createElement("p");
    emptyInline.append("EmptyNodeGamma ", document.createTextNode(""), " EmptyNodeDelta");
    body.append(emptyBlock1, document.createTextNode(""), emptyBlock2, emptyInline);
    await new Promise(r => setTimeout(r, 10));
    input.value = "EmptyNodeAlpha EmptyNodeBeta";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 1", "empty text node between blocks must not insert duplicate space");
    input.value = "EmptyNodeGamma EmptyNodeDelta";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 1", "empty text node between spaces must not insert duplicate space");

    // 4. Custom <style> present -> falls back to getComputedStyle for inline tags (respecting display:none).
    const hiddenSpan = document.createElement("span");
    hiddenSpan.className = "x";
    hiddenSpan.textContent = "secretHiddenMatch";
    const style = document.createElement("style");
    style.textContent = "span.x { display: none; }";
    body.append(style, hiddenSpan);
    await new Promise(r => setTimeout(r, 10));
    assert.equal(raf.pending(), 1, "MutationObserver coalesces into rAF");
    input.value = "secretHiddenMatch";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    computedStyleCalls = 0;
    raf.flush();
    assert.equal(status.textContent, "No matches", "custom <style> display:none hides inline node");
    assert.ok(computedStyleCalls > 4000, `custom <style> triggers full getComputedStyle check (${computedStyleCalls})`);

    // 5. Inline overflow:hidden with 0 clientWidth/clientHeight stays searchable, while block overflow:hidden with 0 height stays hidden.
    const inlineClip = document.createElement("span");
    inlineClip.setAttribute("style", "overflow-x:hidden;overflow-y:hidden");
    inlineClip.textContent = "inlineOverflowVisible";
    const blockClip = document.createElement("div");
    blockClip.setAttribute("style", "display:block;overflow-x:hidden;overflow-y:hidden");
    blockClip.textContent = "blockOverflowHidden";
    body.append(inlineClip, blockClip);
    await new Promise(r => setTimeout(r, 10));
    input.value = "inlineOverflowVisible";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 1", "inline overflow:hidden remains searchable despite 0 client dimensions");
    input.value = "blockOverflowHidden";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "No matches", "block overflow:hidden with 0 clientHeight stays hidden");
  } finally {
    dom.window.close();
  }
}

function syntheticPdf(total = 1, body = "Synthetic Invoice page body") {
  const text = `BT /F1 12 Tf 10 20 Td (${body}) Tj ET`;
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    `<< /Type /Pages /Count ${total} /Kids [${Array.from({ length: total }, (_, i) => `${i + 5} 0 R`).join(" ")}] >>`,
    `<< /Length ${text.length} >>\nstream\n${text}\nendstream`,
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
  ];
  for (let i = 0; i < total; i++) {
    objects.push(`<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 4 0 R >> >> /Contents 3 0 R >>`);
  }
  let pdf = "%PDF-1.7\n";
  const offsets = [0];
  objects.forEach((objBody, i) => {
    offsets.push(pdf.length);
    pdf += `${i + 1} 0 obj\n${objBody}\nendobj\n`;
  });
  const xref = pdf.length;
  pdf += `xref\n0 ${offsets.length}\n0000000000 65535 f \n` + offsets.slice(1).map(o => String(o).padStart(10, "0") + " 00000 n \n").join("");
  return Uint8Array.from(Buffer.from(pdf + `trailer\n<< /Size ${offsets.length} /Root 1 0 R >>\nstartxref\n${xref}\n%%EOF\n`));
}

async function testPdfFind(useBundle) {
  const rawSource = fs.readFileSync(path.join(root, "renderer/pdf-preview.js"), "utf8");
  const source = rawSource.replace(/\r\n/g, "\n").replace(/^import .*;\n/gm, "");
  const bundle = fs.readFileSync(path.join(root, "renderer/pdf-preview.bundle.js"), "utf8");

  const dom = new JSDOM(`<!doctype html><html><body>
    <div id="stage"><div id="pages"></div></div>
  </body></html>`, {
    url: useBundle ? pathToFileURL(path.join(root, "renderer/index.html")).href : "file:///synthetic/renderer/index.html",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  try {
    const { window } = dom;
    const { document } = window;
    window.requestAnimationFrame = fn => setTimeout(fn, 0);
    window.cancelAnimationFrame = id => clearTimeout(id);
    window.getComputedStyle = () => ({ paddingLeft: "0", paddingRight: "0" });
    window.IntersectionObserver = class { observe() {} disconnect() {} };
    window.ResizeObserver = class { observe() {} disconnect() {} };

    const totalPages = 64;
    let getTextCalls = 0;
    let activeTextCalls = 0;
    let maxConcurrent = 0;

    const getDocument = () => ({
      destroyed: false,
      destroy: () => Promise.resolve(),
      promise: Promise.resolve({
        numPages: totalPages,
        async getPage(number) {
          return {
            rotate: 0,
            getViewport: ({ scale }) => ({ width: 595 * scale, height: 842 * scale }),
            async getTextContent() {
              getTextCalls++;
              activeTextCalls++;
              if (activeTextCalls > maxConcurrent) maxConcurrent = activeTextCalls;
              try {
                await new Promise(resolve => setTimeout(resolve, 0));
                const text = number === 64
                  ? "Page 64 Invoice Cafe\u0301 項目尾頁"
                  : `Page ${number} synthetic Invoice body`;
                return { items: [{ str: text, hasEOL: false }] };
              } finally {
                activeTextCalls--;
              }
            },
            render: () => ({ promise: Promise.resolve(), cancel() {} }),
            cleanup() {},
          };
        },
      }),
    });

    const ctx = dom.getInternalVMContext();
    Object.assign(ctx, {
      TextDecoder,
      TextEncoder,
      ReadableStream,
      structuredClone,
      fetch: async () => { throw Error("network forbidden in synthetic fixture"); },
      Path2D: class { addPath() {} },
    });
    if (!useBundle) {
      Object.assign(ctx, { getDocument, PDFWorker: class {}, WorkerMessageHandler: {} });
    }
    const stages = document.getElementById("stage");
    const pages = document.getElementById("pages");
    Object.defineProperty(pages, "clientWidth", { value: 880, configurable: true });
    Object.defineProperty(stages, "clientHeight", { value: 600, configurable: true });
    window.HTMLCanvasElement.prototype.getContext = () => new Proxy(
      { save() {}, restore() {}, scale() {}, getTransform: () => ({ a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 }), measureText: () => ({ width: 10 }) },
      { get: (t, k) => (k in t ? t[k] : () => {}) },
    );

    // WebKit/Chromium provide Promise.withResolvers; Node 20 CI does not. Supply
    // it only inside the synthetic JSDOM VM realm before loading pdf-preview.bundle.js.
    vm.runInContext(`
      if (typeof Promise.withResolvers !== "function") {
        Object.defineProperty(Promise, "withResolvers", { configurable: true, writable: true, value: function () {
          let resolve, reject;
          const promise = new this((res, rej) => { resolve = res; reject = rej; });
          return { promise, resolve, reject };
        } });
      }
    `, ctx);
    vm.runInContext(useBundle ? bundle : source, ctx, { filename: useBundle ? "pdf-preview.bundle.js" : "pdf-preview.js" });
    const controller = new AbortController();
    const pdfBytes = useBundle ? syntheticPdf(totalPages) : Uint8Array.of(1);
    await window.morrowPdf.render({ data: pdfBytes, pages, stage: stages, signal: controller.signal });

    const controls = document.querySelector(".pdf-preview-controls");
    const searchForm = controls.querySelector('form[aria-label="Find in PDF"]');
    const queryInput = searchForm.querySelector('input[type="search"]');
    const resultEl = controls.querySelector(".pdf-preview-result");
    const excerptEl = controls.querySelectorAll(".pdf-preview-result")[1];

    // 1. First search across 64 pages.
    maxConcurrent = 0;
    queryInput.value = "invoice";
    searchForm.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
    await new Promise((resolve, reject) => {
      const started = Date.now();
      const check = () => {
        if (resultEl.textContent.startsWith("Match 1 of 64")) return resolve();
        if (Date.now() - started > 5000) return reject(new Error(`timeout waiting for first PDF find: ${resultEl.textContent}`));
        setTimeout(check, 2);
      };
      check();
    });
    if (!useBundle) {
      assert.ok(maxConcurrent <= 4 && maxConcurrent >= 1, `expected bounded concurrency <= 4, got ${maxConcurrent}`);
    }
    const callsAfterFirst = getTextCalls;

    // 2. Second search on cached 64 pages: 0 new getTextContent calls and < 5 ms!
    queryInput.value = "synthetic";
    const t0 = performance.now();
    searchForm.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
    const waitStart = performance.now();
    const expectedSecond = useBundle ? "Match 1 of 64" : "Match 1 of 63";
    while (!resultEl.textContent.startsWith(expectedSecond) && performance.now() - waitStart < 100) {
      await Promise.resolve();
      if (!resultEl.textContent.startsWith(expectedSecond)) await new Promise(r => setTimeout(r, 0));
    }
    const elapsedMs = performance.now() - t0;
    if (!useBundle) {
      assert.equal(getTextCalls, callsAfterFirst, "second PDF search reuses cached flatTextPromise");
    }
    assert.ok(resultEl.textContent.startsWith(expectedSecond), `expected ${expectedSecond}, got ${resultEl.textContent}`);
    assert.ok(elapsedMs < 5, `second 64-page PDF search (${useBundle ? "bundle" : "source"}) must be < 5 ms, took ${elapsedMs.toFixed(2)} ms`);

    if (!useBundle) {
      // 3. NFC + non-ASCII search matches page 64 ("Cafe\u0301" normalized to "Café", plus CJK).
      queryInput.value = "café 項目";
      searchForm.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
      await new Promise(resolve => {
        const check = () => (resultEl.textContent.startsWith("Match 1 of 1") ? resolve() : setTimeout(check, 1));
        check();
      });
      assert.match(resultEl.textContent, /on page 64\./);
      assert.equal(excerptEl.querySelector("mark").textContent, "Café 項目");
    }

    controller.abort();
  } finally {
    dom.window.close();
  }

  if (useBundle) return;

  // 4. Mid-batch cancellation check when input changes findId before batch resolves.
  const dom2 = new JSDOM(`<!doctype html><html><body>
    <div id="stage"><div id="pages"></div></div>
  </body></html>`, { url: "file:///synthetic/renderer/index.html", runScripts: "outside-only", pretendToBeVisual: true });
  try {
    const { window } = dom2;
    const { document } = window;
    window.requestAnimationFrame = fn => setTimeout(fn, 0);
    window.cancelAnimationFrame = id => clearTimeout(id);
    window.getComputedStyle = () => ({ paddingLeft: "0", paddingRight: "0" });
    window.IntersectionObserver = class { observe() {} disconnect() {} };
    window.ResizeObserver = class { observe() {} disconnect() {} };
    const requestedPages = [];
    const pendingResolvers = [];
    const getDocument = () => ({
      destroyed: false,
      destroy: () => Promise.resolve(),
      promise: Promise.resolve({
        numPages: 12,
        async getPage(number) {
          return {
            rotate: 0,
            getViewport: ({ scale }) => ({ width: 595 * scale, height: 842 * scale }),
            getTextContent: () => {
              requestedPages.push(number);
              if (number === 1) return Promise.resolve({ items: [{ str: "Page 1", hasEOL: false }] });
              return new Promise(resolve => pendingResolvers.push(() => resolve({ items: [{ str: `Page ${number} match`, hasEOL: false }] })));
            },
            render: () => ({ promise: Promise.resolve(), cancel() {} }),
            cleanup() {},
          };
        },
      }),
    });
    const ctx = dom2.getInternalVMContext();
    Object.assign(ctx, { getDocument, PDFWorker: class {}, WorkerMessageHandler: {}, Path2D: class { addPath() {} } });
    const stages = document.getElementById("stage");
    const pages = document.getElementById("pages");
    Object.defineProperty(pages, "clientWidth", { value: 880, configurable: true });
    window.HTMLCanvasElement.prototype.getContext = () => new Proxy(
      { save() {}, restore() {}, scale() {} },
      { get: (t, k) => (k in t ? t[k] : () => {}) },
    );
    vm.runInContext(source, ctx, { filename: "pdf-preview.js" });
    const controller = new AbortController();
    await window.morrowPdf.render({ data: Uint8Array.of(1), pages, stage: stages, signal: controller.signal });
    const controls = document.querySelector(".pdf-preview-controls");
    const searchForm = controls.querySelector('form[aria-label="Find in PDF"]');
    const queryInput = searchForm.querySelector('input[type="search"]');
    const resultEl = controls.querySelector(".pdf-preview-result");

    queryInput.value = "match";
    searchForm.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
    await new Promise(r => setTimeout(r, 15));
    const requestedBeforeCancel = requestedPages.length;
    assert.ok(requestedBeforeCancel <= 9, `bounded batch keeps requests capped, got ${requestedBeforeCancel}`);
    // User types new text -> cancels in-flight search immediately.
    queryInput.value = "other";
    queryInput.dispatchEvent(new window.Event("input", { bubbles: true }));
    for (const r of pendingResolvers.splice(0)) r();
    await new Promise(r => setTimeout(r, 15));
    assert.equal(resultEl.hidden, true, "cancelled search must not show stale results");
    controller.abort();
  } finally {
    dom2.window.close();
  }
}

async function testComposeFindParkStyles() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <dialog id="compose" open>
      <button type="button" id="compose-find-open" aria-expanded="false"></button>
      <div id="compose-editor" contenteditable="true"></div>
      <section id="compose-find-panel" hidden>
        <input type="search" id="compose-find-query" />
        <button type="button" id="compose-find-previous">Previous</button>
        <button type="button" id="compose-find-next">Next</button>
        <button type="button" id="compose-find-close">Close</button>
        <div id="compose-find-replace-row" hidden>
          <input type="text" id="compose-find-replacement" />
          <button type="button" id="compose-find-replace-next">Replace Next</button>
          <button type="button" id="compose-find-replace-all">Replace All</button>
        </div>
        <p id="compose-find-status"></p>
      </section>
    </dialog>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });
  try {
    const { window } = dom;
    const { document } = window;
    createHighlightPolyfill(window);
    makeManualRaf(window);
    const editor = document.getElementById("compose-editor");
    editor.getBoundingClientRect = () => ({ top: 0, bottom: 500, left: 0, right: 500, width: 500, height: 500 });
    window.Range.prototype.getBoundingClientRect = () => ({ top: 10, bottom: 20, left: 0, right: 50, width: 50, height: 10 });
    editor.innerHTML = `<p><span style="color: rgb(0, 0, 255);" data-mail-style="color: rgb(255, 0, 0);">alpha</span> <span style="" data-mail-style="color: rgb(255, 0, 0);">cleared</span></p>`;

    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/mail-html-sanitizer.js"), "utf8"), ctx);
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/compose-find.js"), "utf8"), ctx);

    let insertedHtml = "";
    document.execCommand = (cmd, _ui, html) => {
      if (cmd === "insertHTML") {
        insertedHtml = html;
        editor.innerHTML = html;
      }
      return true;
    };

    window.morrowComposeFind.mount({
      dialog: document.getElementById("compose"),
      editor,
      available: () => true,
      sync: () => {},
    });

    document.getElementById("compose-find-open").click();
    const query = document.getElementById("compose-find-query");
    query.value = "alpha";
    query.dispatchEvent(new window.Event("input", { bubbles: true }));
    document.getElementById("compose-find-replacement").value = "ALPHA";
    document.getElementById("compose-find-replace-next").click();

    assert.equal(/(?<![\w-])style\s*=/i.test(insertedHtml), false, "insertHTML payload must park style attributes");
    assert.equal(insertedHtml.includes("rgb(255, 0, 0)"), false, "stale data-mail-style must not resurrect");
    assert.match(insertedHtml, /data-mail-style="color: rgb\(0, 0, 255\);">ALPHA<\/span>/);
    assert.match(insertedHtml, /data-mail-style="">cleared<\/span>/);
  } finally {
    dom.window.close();
  }
}

async function testReaderFindStickyChrome() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <article id="reader">
      <div class="reader-actions"><div class="reader-summary-actions"></div></div>
      <h2>Long subject</h2>
      <div class="meta">To: many recipients</div>
      <div><div id="body" class="body"><p>First match line</p></div></div>
    </article>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });
  try {
    const { window } = dom;
    const { document } = window;
    createHighlightPolyfill(window);
    const raf = makeManualRaf(window);
    const focusCalls = [];
    const realFocus = window.HTMLElement.prototype.focus;
    window.HTMLElement.prototype.focus = function focusProbe(options) {
      focusCalls.push({ tag: this.tagName, type: this.type || "", options: options || null });
      return realFocus.call(this, options);
    };
    let resizeCb = null;
    window.ResizeObserver = class {
      constructor(cb) { resizeCb = cb; }
      observe() {}
      disconnect() {}
    };
    window.HTMLElement.prototype.scrollIntoView = () => {};
    window.HTMLElement.prototype.getClientRects = () => [{ top: 200, bottom: 220, height: 20 }];
    window.Range.prototype.getClientRects = () => [{ top: 200, bottom: 220, height: 20 }];
    window.Range.prototype.getBoundingClientRect = () => ({ top: 200, bottom: 220, height: 20 });

    const reader = document.getElementById("reader");
    const bar = reader.querySelector(":scope > .reader-actions");
    const controls = bar.querySelector(".reader-summary-actions");
    const body = document.getElementById("body");
    reader.scrollTop = 100;
    reader.getBoundingClientRect = () => ({ top: 0, bottom: 300, height: 300 });
    bar.getBoundingClientRect = () => ({ top: 0, bottom: 50, height: 50 });
    const syncEvents = [];
    window.morrowReaderSticky = { sync: pane => syncEvents.push(pane.querySelector("form.reader-find:not([hidden])") ? "open" : "closed") };

    vm.runInContext(fs.readFileSync(path.join(root, "renderer/reader-find.js"), "utf8"), dom.getInternalVMContext());
    window.morrowReaderFind.mount(reader, controls, body, () => true);
    controls.querySelector("button").click();
    const form = reader.querySelector(":scope > form.reader-find");
    assert.ok(form && !form.hidden, "reader-find mounts directly under #reader so sticky left:0 spans full scrollport");
    assert.equal(form.previousElementSibling, bar, "reader-find mounts directly after .reader-actions even when tall headers precede #body");
    assert.equal(focusCalls.at(-1)?.tag, "INPUT");
    assert.equal(focusCalls.at(-1)?.options?.preventScroll, true, "opening reader-find focuses input with preventScroll:true");
    assert.equal(reader.scrollTop, 100, "opening reader-find preserves scrolled position");

    let panelHeight = 52;
    form.getBoundingClientRect = () => ({ top: 50, bottom: 50 + panelHeight, height: panelHeight });
    resizeCb();
    assert.equal(form.style.getPropertyValue("--reader-find-height"), "52px", "overlay height cancels flow shift");
    panelHeight = 40;
    form.getBoundingClientRect = () => ({ top: 50, bottom: 90, height: 40 });
    resizeCb();
    assert.equal(form.style.getPropertyValue("--reader-find-height"), "40px");

    const input = form.querySelector('input[type="search"]');
    input.value = "First";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    // Sticky chrome = 50 + 40 = 90px -> visible center in [90, 300] is 195; match center = 210 -> scrollTop += 15 -> 115.
    assert.equal(reader.scrollTop, 115, "reveal centers match in visible viewport below sticky action and find bars");
    form.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    assert.equal(form.style.getPropertyValue("--reader-find-height"), "");
    assert.deepEqual(syncEvents.filter((v, i, arr) => i === 0 || arr[i - 1] !== v), ["open", "closed"]);
  } finally {
    dom.window.close();
  }
}

async function run() {
  await testComposeFind();
  await testComposeFindParkStyles();
  await testReaderFind();
  await testReaderFindStickyChrome();
  await testPdfFind(false);
  await testPdfFind(true);
  console.log("find-smoothness-ok: Compose Find observer disconnect + coalescing, Reader Find rAF + ASCII indexOf + plain-inline layout skip + sticky reveal offset, PDF Find flatTextPromise cache (<5ms) + 4-page bounded batches + cancellation");
}

module.exports = { run };
if (require.main === module) {
  const watchdog = setTimeout(() => { console.error("check-find-smoothness exceeded 20s"); process.exit(1); }, 20000);
  run().then(() => clearTimeout(watchdog), err => { clearTimeout(watchdog); console.error(err); process.exitCode = 1; });
}
