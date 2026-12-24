"use strict";

// Regression & performance verification for Phase 2 Wave 2 Slice B (P2-W2-B):
// 1. renderer/pdf-preview.js: shutdown() zeroes all entry.canvas width/height before DOM removal
// 2. renderer/attachment-data-preview.js: 100x32 CSV/TSV & 250-row ZIP assemble in detached DocumentFragments
// 3. renderer/image-preview.js: monotonic preview token aborts stale img.decode()/sizing on rapid Left/Right navigation

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");

function readNormalized(relPath) {
  return fs.readFileSync(path.join(root, relPath), "utf8").replace(/\r\n/g, "\n");
}

function tick(ms = 1) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function gate() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function until(predicate, timeoutMs = 2000, label = "condition") {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await tick(2);
  }
  assert.ok(predicate(), `timed out waiting for ${label}`);
}

// ---------------------------------------------------------------------------
// 1. PDF preview: shutdown() releases GPU canvas backing bitmaps (width=0, height=0)
// ---------------------------------------------------------------------------
async function testPdfShutdownZeroesAllCanvases() {
  const source = readNormalized("renderer/pdf-preview.js").replace(/^import .*;\r?\n/gm, "");

  function makePdfHarness({ total = 3, failPaint = false } = {}) {
    const events = [];
    const canvases = [];
    const observers = [];
    const resizes = [];
    const tasks = [];

    class Element {
      constructor(tag = "div") {
        this.tagName = tag;
        this.childNodes = [];
        this.attrs = {};
        this.listeners = {};
        this.className = "";
        this.hidden = false;
        this.clientWidth = 800;
        this.classList = { add() {}, remove() {}, toggle() {} };
        this._width = 0;
        this._height = 0;
        this.context = new Proxy(
          {
            canvas: this,
            getTransform: () => ({ a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 }),
          },
          { get: (t, k) => (k in t ? t[k] : () => {}) },
        );
        if (tag === "canvas") canvases.push(this);
      }
      set width(v) {
        this._width = v;
        if (this.tagName === "canvas" && v === 0) events.push("canvas-width-0");
      }
      get width() { return this._width; }
      set height(v) {
        this._height = v;
        if (this.tagName === "canvas" && v === 0) events.push("canvas-height-0");
      }
      get height() { return this._height; }
      append(...children) {
        for (const child of children) {
          if (child.parent) child.remove();
          child.parent = this;
          this.childNodes.push(child);
        }
      }
      appendChild(child) {
        this.append(child);
        return child;
      }
      insertBefore(child, ref) {
        if (child.parent) child.remove();
        child.parent = this;
        const idx = this.childNodes.indexOf(ref);
        if (idx === -1) this.childNodes.push(child);
        else this.childNodes.splice(idx, 0, child);
      }
      replaceChildren(...children) {
        if (this.id === "pages") events.push("pages-replaceChildren");
        for (const child of this.childNodes) child.parent = null;
        this.childNodes = [];
        this.append(...children);
      }
      remove() {
        if (this.parent) {
          const i = this.parent.childNodes.indexOf(this);
          if (i >= 0) this.parent.childNodes.splice(i, 1);
          this.parent = null;
        }
      }
      setAttribute(k, v) { this.attrs[k] = String(v); }
      getAttribute(k) { return this.attrs[k] ?? null; }
      removeAttribute(k) { delete this.attrs[k]; }
      addEventListener(e, fn) { this.listeners[e] = fn; }
      removeEventListener(e, fn) { if (this.listeners[e] === fn) delete this.listeners[e]; }
      getContext() { return this.context; }
    }

    const pages = new Element("div");
    pages.id = "pages";
    const stage = new Element("div");
    stage.id = "stage";

    const document = {
      createElement: (tag) => new Element(tag),
      createTextNode: (text) => ({ data: String(text), remove() {} }),
      activeElement: null,
    };

    class IntersectionObserver {
      constructor(cb) { this.cb = cb; this.disconnected = false; observers.push(this); }
      observe() {}
      disconnect() { this.disconnected = true; }
    }
    class ResizeObserver {
      constructor(cb) { this.cb = cb; this.disconnected = false; resizes.push(this); }
      observe() {}
      disconnect() { this.disconnected = true; }
    }

    const getDocument = () => {
      const task = {
        destroyed: false,
        destroy() {
          this.destroyed = true;
          return Promise.resolve();
        },
        promise: Promise.resolve({
          numPages: total,
          async getPage(number) {
            return {
              rotate: 0,
              getViewport: ({ scale }) => ({ width: 595 * scale, height: 842 * scale }),
              getTextContent: async () => ({ items: [{ str: `Page ${number}`, hasEOL: false }] }),
              render: () => ({
                promise: failPaint ? Promise.reject(new Error("synthetic paint fail")) : Promise.resolve(),
                cancel() {},
              }),
              cleanup() {},
            };
          },
        }),
      };
      tasks.push(task);
      return task;
    };

    const window = {
      location: { href: "file:///synthetic/renderer/index.html" },
      devicePixelRatio: 2,
      requestAnimationFrame: (fn) => setTimeout(fn, 0),
      cancelAnimationFrame: clearTimeout,
    };

    const ctx = vm.createContext({
      window,
      document,
      console,
      URL,
      Uint8Array,
      AbortController,
      AbortSignal,
      setTimeout,
      clearTimeout,
      performance,
      getComputedStyle: () => ({ paddingLeft: "0", paddingRight: "0" }),
      IntersectionObserver,
      ResizeObserver,
      requestAnimationFrame: window.requestAnimationFrame,
      cancelAnimationFrame: window.cancelAnimationFrame,
      getDocument,
      PDFWorker: class {},
      WorkerMessageHandler: {},
    });
    vm.runInContext(source, ctx, { filename: "pdf-preview.js" });

    return { window, pages, stage, canvases, events, observers, resizes, tasks };
  }

  // 1a. Normal close via AbortController: all 3 canvases zeroed to 0x0 on shutdown()
  const h = makePdfHarness({ total: 3, failPaint: false });
  const controller = new AbortController();
  await h.window.morrowPdf.render({
    data: Uint8Array.of(1, 2, 3),
    pages: h.pages,
    stage: h.stage,
    signal: controller.signal,
  });
  await until(() => h.pages.childNodes.length === 3, 2000, "all 3 PDF pages admitted");
  assert.equal(h.canvases.length, 3);
  for (const canvas of h.canvases) {
    assert.ok(canvas.width > 0 && canvas.height > 0, "canvas has non-zero backing dimensions before shutdown");
  }
  controller.abort();
  for (const canvas of h.canvases) {
    assert.equal(canvas.width, 0, "shutdown() must zero canvas.width");
    assert.equal(canvas.height, 0, "shutdown() must zero canvas.height");
  }
  assert.equal(h.tasks[0].destroyed, true);
  assert.equal(h.observers[0].disconnected, true);
  assert.equal(h.resizes[0].disconnected, true);

  // 1b. Paint error path: canvas is zeroed BEFORE pages.replaceChildren() removes DOM nodes
  const errHarness = makePdfHarness({ total: 1, failPaint: true });
  await assert.rejects(
    errHarness.window.morrowPdf.render({
      data: Uint8Array.of(1),
      pages: errHarness.pages,
      stage: errHarness.stage,
      signal: new AbortController().signal,
    }),
    /synthetic paint fail/,
  );
  assert.equal(errHarness.canvases.length, 1);
  assert.equal(errHarness.canvases[0].width, 0, "error shutdown zeroes canvas.width");
  assert.equal(errHarness.canvases[0].height, 0, "error shutdown zeroes canvas.height");
  const zeroIdx = errHarness.events.indexOf("canvas-width-0");
  const lastClearIdx = errHarness.events.lastIndexOf("pages-replaceChildren");
  assert.ok(zeroIdx >= 0 && lastClearIdx > zeroIdx, "canvas zeroing must occur before final DOM removal");
}

// ---------------------------------------------------------------------------
// 2. attachment-data-preview.js: DocumentFragment batching for 100x32 CSV/TSV & 250-row ZIP
// ---------------------------------------------------------------------------
function testAttachmentDataPreviewDocumentFragmentBatching() {
  const source = readNormalized("renderer/attachment-data-preview.js");
  let fragmentCount = 0;
  let containerReplaceCalls = 0;
  const tbodyAppendCalls = [];
  const theadRowAppendCalls = [];

  class Node {
    constructor(tag) {
      this.tagName = tag;
      this.childNodes = [];
      this.hidden = false;
      this.textContent = "";
      this.scope = "";
      this.className = "";
    }
    appendChild(child) {
      if (this.tagName === "tbody") {
        tbodyAppendCalls.push({ isFragment: child.isFragment === true, count: child.isFragment ? child.childNodes.length : 1 });
      }
      if (this.tagName === "tr" && child.isFragment) {
        theadRowAppendCalls.push({ isFragment: true, count: child.childNodes.length });
      }
      if (child.isFragment) {
        const moved = child.childNodes.splice(0);
        for (const item of moved) this.childNodes.push(item);
      } else {
        this.childNodes.push(child);
      }
      return child;
    }
    append(...children) {
      for (const child of children) this.appendChild(child);
    }
    replaceChildren(...children) {
      if (this.id === "attachment-preview-data") {
        containerReplaceCalls += 1;
      }
      this.childNodes = [];
      for (const child of children) this.appendChild(child);
    }
  }

  class Fragment extends Node {
    constructor() {
      super("#document-fragment");
      this.isFragment = true;
    }
  }

  const container = new Node("div");
  container.id = "attachment-preview-data";
  const status = new Node("p");
  status.id = "attachment-preview-status";

  const document = {
    getElementById: (id) => (id === "attachment-preview-data" ? container : null),
    createElement: (tag) => new Node(tag),
    createDocumentFragment: () => {
      fragmentCount += 1;
      return new Fragment();
    },
  };

  const window = {};
  vm.runInNewContext(source, { window, document, Intl, Date, Array, String, Number, Boolean, Object });
  const api = window.morrowAttachmentDataPreview;
  assert.ok(api && typeof api.render === "function");

  // 2a. 100x32 CSV table
  const csvRows = Array.from({ length: 100 }, (_, r) =>
    Array.from({ length: 32 }, (_, c) => `R${r}C${c}`),
  );
  api.render({ type: "csv", columns: 32, total: 150, rows: csvRows, shortened: true }, status);

  assert.ok(fragmentCount >= 2, "CSV render must use DocumentFragment(s)");
  assert.equal(containerReplaceCalls, 1, "CSV render must insert into container in a single DOM operation");
  assert.equal(theadRowAppendCalls.length, 1, "CSV header columns must be inserted in a single fragment append");
  assert.equal(theadRowAppendCalls[0].count, 32);
  assert.equal(tbodyAppendCalls.length, 1, "CSV body rows must be inserted in a single fragment append");
  assert.equal(tbodyAppendCalls[0].isFragment, true);
  assert.equal(tbodyAppendCalls[0].count, 100);
  assert.equal(container.hidden, false);
  const csvTable = container.childNodes[0];
  assert.equal(csvTable.tagName, "table");
  assert.equal(csvTable.childNodes[0].tagName, "caption");
  assert.equal(csvTable.childNodes[0].textContent, "CSV · Delimiter: comma");
  const csvTheadRow = csvTable.childNodes[1].childNodes[0];
  assert.equal(csvTheadRow.childNodes.length, 32);
  assert.equal(csvTheadRow.childNodes[0].scope, "col");
  assert.equal(csvTheadRow.childNodes[31].textContent, "32");
  const csvTbody = csvTable.childNodes[2];
  assert.equal(csvTbody.childNodes.length, 100);
  assert.equal(csvTbody.childNodes[99].childNodes.length, 32);
  assert.equal(csvTbody.childNodes[99].childNodes[31].textContent, "R99C31");
  assert.match(status.textContent, /Showing 100 of 150 rows · 100-row preview limit\./);
  assert.match(status.textContent, /32 columns/);

  // 2b. 250-row ZIP directory
  const prevFragments = fragmentCount;
  containerReplaceCalls = 0;
  tbodyAppendCalls.length = 0;
  theadRowAppendCalls.length = 0;
  const zipEntries = Array.from({ length: 250 }, (_, i) => ({
    name: `folder/file-${i + 1}.txt`,
    bytes: (i + 1) * 1024,
  }));
  api.render({ type: "zip", entries: zipEntries }, status);

  assert.ok(fragmentCount > prevFragments, "ZIP render must use DocumentFragment(s)");
  assert.equal(containerReplaceCalls, 1, "ZIP render must insert into container in a single DOM operation");
  assert.equal(tbodyAppendCalls.length, 1, "ZIP directory rows must be inserted in a single fragment append");
  assert.equal(tbodyAppendCalls[0].isFragment, true);
  assert.equal(tbodyAppendCalls[0].count, 250);
  const zipTable = container.childNodes[0];
  assert.equal(zipTable.childNodes[0].textContent, "ZIP directory");
  const zipTbody = zipTable.childNodes[2];
  assert.equal(zipTbody.childNodes.length, 250);
  assert.equal(zipTbody.childNodes[0].childNodes[0].textContent, "folder/file-1.txt");
  assert.equal(zipTbody.childNodes[0].childNodes[1].textContent, "1024");
  assert.equal(zipTbody.childNodes[249].childNodes[0].textContent, "folder/file-250.txt");
  assert.equal(zipTbody.childNodes[249].childNodes[1].textContent, String(250 * 1024));
  assert.equal(status.textContent, "250 entries · 250-entry preview limit.");

  // 2c. TSV delimiter caption
  api.render({ type: "tsv", columns: 2, total: 1, rows: [["A", "B"]] }, null);
  assert.equal(container.childNodes[0].childNodes[0].textContent, "TSV · Delimiter: tab");
}

// ---------------------------------------------------------------------------
// 3. image-preview.js: monotonic preview token aborts stale decode/sizing on rapid Left/Right nav
// ---------------------------------------------------------------------------
async function testImagePreviewMonotonicToken() {
  const source = readNormalized("renderer/image-preview.js");

  function makeEl(tag, extra = {}) {
    const classes = new Set();
    const attrs = new Map();
    const listeners = new Map();
    const styles = new Map();
    return {
      tagName: tag.toUpperCase(),
      hidden: false,
      textContent: "",
      scrollLeft: 0,
      scrollTop: 0,
      clientWidth: 600,
      clientHeight: 400,
      scrollWidth: 600,
      scrollHeight: 400,
      style: {
        setProperty(k, v) { styles.set(k, v); },
        removeProperty(k) { styles.delete(k); delete this[k]; },
      },
      classList: {
        add(c) { classes.add(c); },
        remove(c) { classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, force) {
          if (force) classes.add(c);
          else classes.delete(c);
          return classes.has(c);
        },
      },
      setAttribute(k, v) { attrs.set(k, String(v)); },
      getAttribute(k) { return attrs.get(k) ?? null; },
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(fn);
      },
      dispatchEvent(ev) {
        for (const fn of listeners.get(ev.type) || []) fn(ev);
      },
      hasPointerCapture() { return false; },
      releasePointerCapture() {},
      getBoundingClientRect() { return { left: 0, top: 0, width: 600, height: 400 }; },
      ...extra,
    };
  }

  const controls = makeEl("div");
  const stage = makeEl("div");
  const image = makeEl("img", { naturalWidth: 0, naturalHeight: 0 });
  const previous = makeEl("button");
  const next = makeEl("button");
  const count = makeEl("span");
  const zoom = makeEl("span");
  const zoomIn = makeEl("button");
  const zoomOut = makeEl("button");
  const actual = makeEl("button");
  const fit = makeEl("button");

  const map = {
    ".image-preview-controls": controls,
    "#attachment-preview-stage": stage,
    "#attachment-preview-image": image,
    "[data-image-previous]": previous,
    "[data-image-next]": next,
    "[data-image-count]": count,
    "[data-image-zoom]": zoom,
    "[data-image-zoom-in]": zoomIn,
    "[data-image-zoom-out]": zoomOut,
    "[data-image-actual]": actual,
    "[data-image-fit]": fit,
  };
  const dialog = makeEl("dialog", {
    open: true,
    querySelector: (sel) => map[sel] || null,
  });

  const resizeObservers = [];
  class ResizeObserver {
    constructor(cb) { this.cb = cb; this.observed = false; resizeObservers.push(this); }
    observe() { this.observed = true; }
    disconnect() { this.observed = false; }
  }

  const windowObj = { devicePixelRatio: 1 };
  const ctx = vm.createContext({ window: windowObj, ResizeObserver });
  vm.runInContext(source, ctx, { filename: "image-preview.js" });

  const email = {
    accountId: "acct-1",
    id: "msg-1",
    folderId: "INBOX",
    bodyEpoch: 1,
    attachments: [
      { id: "img-1", filename: "first.png", mimeType: "image/png" },
      { id: "img-2", filename: "second.png", mimeType: "image/png" },
      { id: "img-3", filename: "third.png", mimeType: "image/png" },
    ],
  };

  const dimsByFile = {
    "img-1": { w: 1200, h: 900 },
    "img-2": { w: 800, h: 400 },
    "img-3": { w: 300, h: 200 },
  };
  const pendingDecodes = new Map();
  const tokens = [];

  const preview = windowObj.morrowImagePreview.create(
    dialog,
    (file) => (String(file.mimeType || "").startsWith("image/") ? "image" : ""),
    (msg, file, getOwner) => {
      const tok = preview.show(msg, file, getOwner);
      tokens.push({ id: file.id, tok });
      const d = dimsByFile[file.id];
      const g = gate();
      image.decode = () => g.promise;
      image.naturalWidth = d.w;
      image.naturalHeight = d.h;
      pendingDecodes.set(file.id, { gate: g, promise: preview.decode(tok), tok });
    },
  );

  // Open img-1 (decode held pending)
  const tok1 = preview.show(email, email.attachments[0], () => email);
  const g1 = gate();
  image.decode = () => g1.promise;
  image.naturalWidth = dimsByFile["img-1"].w;
  image.naturalHeight = dimsByFile["img-1"].h;
  const decode1Promise = preview.decode(tok1);

  const keyEvent = (key) => ({
    type: "keydown",
    key,
    target: stage,
    altKey: false,
    ctrlKey: false,
    metaKey: false,
    defaultPrevented: false,
    preventDefault() { this.defaultPrevented = true; },
    stopPropagation() {},
  });

  // Rapidly press ArrowRight twice: img-1 -> img-2 -> img-3 before img-1 or img-2 finishes decoding
  dialog.dispatchEvent(keyEvent("ArrowRight"));
  dialog.dispatchEvent(keyEvent("ArrowRight"));

  const tok2 = pendingDecodes.get("img-2").tok;
  const tok3 = pendingDecodes.get("img-3").tok;
  assert.ok(tok1 < tok2 && tok2 < tok3, "preview tokens must be strictly monotonically increasing");
  assert.match(count.textContent, /^Image 3 of 3 · third\.png$/);

  // img-3 finishes decoding first -> applies 300x200 sizing
  pendingDecodes.get("img-3").gate.resolve();
  assert.equal(await pendingDecodes.get("img-3").promise, true);
  assert.equal(image.style.width, "300px");
  assert.equal(image.style.height, "200px");
  assert.equal(zoom.textContent, "Fit · 100%");

  // Now stale img-1 and img-2 decodes resolve late -> MUST be discarded and never overwrite img-3!
  image.naturalWidth = 9999;
  image.naturalHeight = 9999;
  g1.resolve();
  pendingDecodes.get("img-2").gate.resolve();
  assert.equal(await decode1Promise, false, "stale img-1 decode must be aborted");
  assert.equal(await pendingDecodes.get("img-2").promise, false, "stale img-2 decode must be aborted");
  assert.equal(preview.ready(tok1), false, "stale ready(tok1) must be rejected");
  assert.equal(preview.ready(tok2), false, "stale ready(tok2) must be rejected");
  assert.equal(image.style.width, "300px", "stale decodes must not overwrite img-3 width");
  assert.equal(image.style.height, "200px", "stale decodes must not overwrite img-3 height");
  assert.equal(zoom.textContent, "Fit · 100%");

  // Rapid ArrowLeft back to img-2, then clear() while decode is pending -> must abort decode
  dialog.dispatchEvent(keyEvent("ArrowLeft"));
  const backEntry = pendingDecodes.get("img-2");
  preview.clear();
  backEntry.gate.resolve();
  assert.equal(await backEntry.promise, false, "clear() must abort in-flight decode");
  assert.equal(image.style.width, undefined, "clear() keeps image dimensions reset");
  assert.equal(resizeObservers[0].observed, false, "ResizeObserver stays disconnected after clear()");
}

async function main() {
  await testPdfShutdownZeroesAllCanvases();
  testAttachmentDataPreviewDocumentFragmentBatching();
  await testImagePreviewMonotonicToken();
  console.log("p2-w2b-attachment-preview-perf-ok: PDF canvas release, DocumentFragment batching (100x32 CSV & 250 ZIP), and monotonic image token abort verified");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
