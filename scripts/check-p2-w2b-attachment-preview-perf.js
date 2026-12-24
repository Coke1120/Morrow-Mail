"use strict";

// Regression & performance verification for Phase 2 Wave 2 Slice B (P2-W2-B):
// 1. renderer/pdf-preview.js & renderer/pdf-preview.bundle.js: shutdown() zeroes all entry.canvas width/height before DOM removal
// 2. renderer/attachment-data-preview.js: 100x32 CSV/TSV & 250-row ZIP assemble in detached DocumentFragments
// 3. renderer/image-preview.js: monotonic preview token aborts stale img.decode()/sizing on rapid sync & async Left/Right navigation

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

  // 1c. Shipped renderer/pdf-preview.bundle.js: shutdown() zeroes all real PDF.js page canvases
  function syntheticPdf(total = 2, width = 595, height = 842, body = "Synthetic bundle PDF") {
    const text = `BT /F1 12 Tf 10 20 Td (${body}) Tj ET`;
    const objects = [
      "<< /Type /Catalog /Pages 2 0 R >>",
      `<< /Type /Pages /Count ${total} /Kids [${Array.from({ length: total }, (_, i) => `${i + 5} 0 R`).join(" ")}] >>`,
      `<< /Length ${text.length} >>\nstream\n${text}\nendstream`,
      "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    ];
    for (let i = 0; i < total; i++) {
      objects.push(`<< /Type /Page /Parent 2 0 R /MediaBox [0 0 ${width} ${height}] /Resources << /Font << /F1 4 0 R >> >> /Contents 3 0 R >>`);
    }
    let pdf = "%PDF-1.7\n";
    const offsets = [0];
    objects.forEach((obj, i) => {
      offsets.push(pdf.length);
      pdf += `${i + 1} 0 obj\n${obj}\nendobj\n`;
    });
    const xref = pdf.length;
    pdf += `xref\n0 ${offsets.length}\n0000000000 65535 f \n`
      + offsets.slice(1).map((offset) => String(offset).padStart(10, "0") + " 00000 n \n").join("");
    return Uint8Array.from(Buffer.from(pdf + `trailer\n<< /Size ${offsets.length} /Root 1 0 R >>\nstartxref\n${xref}\n%%EOF\n`));
  }

  const bundleSource = readNormalized("renderer/pdf-preview.bundle.js");
  const bundleCanvases = [];
  const bundleObservers = [];
  const bundleResizes = [];

  class BundleElement {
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
          measureText: () => ({ width: 10 }),
        },
        { get: (t, k) => (k in t ? t[k] : () => {}) },
      );
      if (tag === "canvas") bundleCanvases.push(this);
    }
    set width(v) { this._width = v; }
    get width() { return this._width; }
    set height(v) { this._height = v; }
    get height() { return this._height; }
    append(...children) {
      for (const child of children) {
        if (child.parent) child.remove();
        child.parent = this;
        this.childNodes.push(child);
      }
    }
    appendChild(child) { this.append(child); return child; }
    insertBefore(child, ref) {
      if (child.parent) child.remove();
      child.parent = this;
      const idx = this.childNodes.indexOf(ref);
      if (idx === -1) this.childNodes.push(child);
      else this.childNodes.splice(idx, 0, child);
    }
    replaceChildren(...children) {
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

  const bundlePages = new BundleElement("div");
  const bundleStage = new BundleElement("div");
  const bundleWindow = {
    location: { href: "file:///synthetic/renderer/index.html" },
    devicePixelRatio: 2,
    requestAnimationFrame: (fn) => setTimeout(fn, 0),
    cancelAnimationFrame: clearTimeout,
  };
  const bundleCtx = vm.createContext({
    window: bundleWindow,
    document: {
      createElement: (tag) => new BundleElement(tag),
      createTextNode: (text) => ({ data: String(text), remove() {} }),
      activeElement: null,
    },
    console,
    URL,
    Uint8Array,
    ArrayBuffer,
    AbortController,
    AbortSignal,
    TextDecoder,
    TextEncoder,
    ReadableStream,
    structuredClone,
    setTimeout,
    clearTimeout,
    performance,
    getComputedStyle: () => ({ paddingLeft: "0", paddingRight: "0" }),
    IntersectionObserver: class {
      constructor() { this.disconnected = false; bundleObservers.push(this); }
      observe() {}
      disconnect() { this.disconnected = true; }
    },
    ResizeObserver: class {
      constructor() { this.disconnected = false; bundleResizes.push(this); }
      observe() {}
      disconnect() { this.disconnected = true; }
    },
    requestAnimationFrame: bundleWindow.requestAnimationFrame,
    cancelAnimationFrame: bundleWindow.cancelAnimationFrame,
    fetch: async () => { throw new Error("network forbidden in synthetic bundle check"); },
    Path2D: class { addPath() {} },
  });
  vm.runInContext(`
    if (typeof Promise.withResolvers !== "function") {
      Object.defineProperty(Promise, "withResolvers", { configurable: true, writable: true, value: function () {
        let resolve, reject;
        const promise = new this((res, rej) => { resolve = res; reject = rej; });
        return { promise, resolve, reject };
      } });
    }
  `, bundleCtx);
  vm.runInContext(bundleSource, bundleCtx, { filename: "pdf-preview.bundle.js" });

  const bundleController = new AbortController();
  await bundleWindow.morrowPdf.render({
    data: syntheticPdf(2),
    pages: bundlePages,
    stage: bundleStage,
    signal: bundleController.signal,
  });
  await until(() => bundlePages.childNodes.length === 2, 2000, "shipped bundle admitted 2 PDF pages");
  assert.equal(bundleCanvases.length, 2, "shipped bundle created 2 canvases");
  for (const canvas of bundleCanvases) {
    assert.ok(canvas.width > 0 && canvas.height > 0, "shipped bundle canvas has non-zero dimensions before shutdown");
  }
  bundleController.abort();
  for (const canvas of bundleCanvases) {
    assert.equal(canvas.width, 0, "shipped pdf-preview.bundle.js shutdown() must zero canvas.width");
    assert.equal(canvas.height, 0, "shipped pdf-preview.bundle.js shutdown() must zero canvas.height");
  }
  assert.equal(bundleObservers[0].disconnected, true, "shipped bundle disconnects IntersectionObserver");
  assert.equal(bundleResizes[0].disconnected, true, "shipped bundle disconnects ResizeObserver");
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

// ---------------------------------------------------------------------------
// 3b. image-preview.js: async Promise.resolve().then(...) selectFile, isCurrent split, and decode() reject semantics
// ---------------------------------------------------------------------------
async function testImagePreviewAsyncSelectAndDecodeReject() {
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

  class ResizeObserver {
    observe() {}
    disconnect() {}
  }

  const windowObj = { devicePixelRatio: 1 };
  const ctx = vm.createContext({ window: windowObj, ResizeObserver });
  vm.runInContext(source, ctx, { filename: "image-preview.js" });

  const email = {
    accountId: "acct-1",
    id: "msg-async",
    folderId: "INBOX",
    bodyEpoch: 1,
    attachments: [
      { id: "img-1", filename: "first.png", mimeType: "image/png" },
      { id: "img-2", filename: "second.png", mimeType: "image/png" },
      { id: "img-3", filename: "third.png", mimeType: "image/png" },
    ],
  };

  const selectedIds = [];
  const pendingDecodes = new Map();

  const preview = windowObj.morrowImagePreview.create(
    dialog,
    (file) => (String(file.mimeType || "").startsWith("image/") ? "image" : ""),
    (msg, file, getOwner) => {
      selectedIds.push(file.id);
      Promise.resolve().then(() => {
        const tok = preview.show(msg, file, getOwner);
        const g = gate();
        image.decode = () => g.promise;
        image.naturalWidth = 300;
        image.naturalHeight = 200;
        pendingDecodes.set(file.id, { gate: g, promise: preview.decode(tok), tok });
      });
    },
  );

  // Open img-1 with pending decode
  const tok1 = preview.show(email, email.attachments[0], () => email);
  const g1 = gate();
  image.decode = () => g1.promise;
  image.naturalWidth = 1200;
  image.naturalHeight = 900;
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

  // Press ArrowRight twice before async selectFile microtasks run: img-1 -> img-2 -> img-3
  dialog.dispatchEvent(keyEvent("ArrowRight"));
  assert.equal(preview.isCurrent(true), true, "isCurrent(true) must stay true during async navigate() so syncAttachmentPreview does not close dialog");
  assert.equal(preview.isCurrent(), false, "isCurrent() must be false during async navigate() to block stale img-1 decode");
  assert.equal(preview.isCurrent(false, tok1), false, "isCurrent(false, staleToken) must be false");
  assert.equal(preview.isCurrent(true, tok1), false, "isCurrent(true, staleToken) must be false");

  dialog.dispatchEvent(keyEvent("ArrowRight"));
  assert.deepEqual(selectedIds, ["img-2", "img-3"], "rapid ArrowRight presses with async selectFile must not drop keys or deadlock");
  assert.equal(preview.isCurrent(true), true, "isCurrent(true) remains true across consecutive async navigations");
  assert.equal(preview.isCurrent(), false, "isCurrent() stays false until new show() commits");

  // Stale img-1 decode rejects -> must return false, NOT throw
  g1.reject(new Error("aborted stale img-1 decode"));
  assert.equal(await decode1Promise, false, "stale token image.decode() rejection must return false");

  // Flush microtasks so async selectFile show() calls commit img-2 then img-3
  await tick(5);
  assert.match(count.textContent, /^Image 3 of 3 · third\.png$/);
  const entry2 = pendingDecodes.get("img-2");
  const entry3 = pendingDecodes.get("img-3");
  assert.ok(entry2 && entry3, "both async selectFile calls must complete");
  assert.equal(preview.isCurrent(), true, "isCurrent() is true once img-3 show() commits");
  assert.equal(preview.isCurrent(true), true, "isCurrent(true) is true once img-3 show() commits");
  assert.equal(preview.isCurrent(false, entry3.tok), true, "isCurrent(false, currentToken) is true");
  assert.equal(preview.isCurrent(false, entry2.tok), false, "isCurrent(false, staleToken) is false");

  // Stale img-2 decode rejects -> returns false
  entry2.gate.reject(new Error("aborted stale img-2 decode"));
  assert.equal(await entry2.promise, false, "stale img-2 decode rejection must return false");

  // Current img-3 decode rejects -> MUST still throw
  entry3.gate.reject(new Error("corrupt current image"));
  await assert.rejects(entry3.promise, /corrupt current image/, "current token image.decode() rejection must still throw");
}

async function main() {
  await testPdfShutdownZeroesAllCanvases();
  testAttachmentDataPreviewDocumentFragmentBatching();
  await testImagePreviewMonotonicToken();
  await testImagePreviewAsyncSelectAndDecodeReject();
  console.log("p2-w2b-attachment-preview-perf-ok: PDF canvas release (source + bundle), DocumentFragment batching (100x32 CSV & 250 ZIP), and monotonic image token abort (sync + async) verified");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
