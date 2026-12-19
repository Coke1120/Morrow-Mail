// Verify-first & regression checks for R15-W1a attachment preview, ZIP save & Windows preload fixes:
// 1. [P1] saveAttachmentsZip filters out attachments without `id`
// 2. [P1] Corrupt PDF or page-1 paint failure clears & hides #attachment-preview-pages
// 3. [P2] openMessage/paintReaderPending close old Reader PDF preview; syncAttachmentPreview checks id+accountId; Peek PDF survives Reader redraw
// 4. [P2] Windows preload LARGE_PAYLOAD_CHANNELS allows >4 KiB for 5 attachment channels
// 5. [UX #1] Save as ZIP passes sanitized subject-derived filename (fallback attachments.zip)
// 6. [UX #2] PDF preview defers full-text extraction for pages 2..N until Find is triggered (and caches)
// 7. [UX #3] Image preview zoom shortcuts (+/=/-/0/1) work immediately when focus is on Close/controls (not text inputs)
//
// Run offline JSDOM checks: node scripts/check-r15-w1a-attachment-preview-ux.js
// Run live Headless Chrome CDP checks: node scripts/check-r15-w1a-attachment-preview-ux.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { pathToFileURL } = require("node:url");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function tick(ms = 0) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function until(predicate, timeoutMs = 4000, message = "condition timed out") {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await tick(5);
  }
  throw new Error(message);
}

function loadAppJsWithoutAutoBoot() {
  return fs
    .readFileSync(path.join(root, "renderer", "app.js"), "utf8")
    .replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
}

function stripModuleImports(source) {
  return source.replace(/\r\n/g, "\n").replace(/^import .*;\n/gm, "");
}

function patchDialogPrototype(window) {
  if (!window.HTMLDialogElement.prototype.showModal) {
    window.HTMLDialogElement.prototype.showModal = function () {
      this.open = true;
      this.setAttribute("open", "");
    };
  }
  if (!window.HTMLDialogElement.prototype.close) {
    window.HTMLDialogElement.prototype.close = function () {
      if (!this.open) return;
      this.open = false;
      this.removeAttribute("open");
      this.dispatchEvent(new window.Event("close"));
    };
  }
}

function syntheticPdfBytes(total = 1, width = 595, height = 842, pageTextFn = (n) => `Synthetic Page ${n}`) {
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "", // placeholder for Pages
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
  ];
  const kids = [];
  for (let i = 0; i < total; i += 1) {
    const escaped = String(pageTextFn(i + 1)).replace(/[()\\]/g, "\\$&");
    const stream = `BT /F1 12 Tf 20 20 Td (${escaped}) Tj ET`;
    const contentNum = objects.length + 1;
    objects.push(`<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`);
    const pageNum = objects.length + 1;
    kids.push(`${pageNum} 0 R`);
    objects.push(`<< /Type /Page /Parent 2 0 R /MediaBox [0 0 ${width} ${height}] /Resources << /Font << /F1 3 0 R >> >> /Contents ${contentNum} 0 R >>`);
  }
  objects[1] = `<< /Type /Pages /Count ${total} /Kids [${kids.join(" ")}] >>`;

  let pdf = "%PDF-1.7\n";
  const offsets = [0];
  objects.forEach((obj, i) => {
    offsets.push(pdf.length);
    pdf += `${i + 1} 0 obj\n${obj}\nendobj\n`;
  });
  const xref = pdf.length;
  pdf += `xref\n0 ${offsets.length}\n0000000000 65535 f \n`
    + offsets.slice(1).map((offset) => `${String(offset).padStart(10, "0")} 00000 n \n`).join("");
  pdf += `trailer\n<< /Size ${offsets.length} /Root 1 0 R >>\nstartxref\n${xref}\n%%EOF\n`;
  return Uint8Array.from(Buffer.from(pdf, "ascii"));
}

function createIndexDom() {
  const html = fs.readFileSync(path.join(root, "renderer", "index.html"), "utf8");
  const dom = new JSDOM(html, {
    url: pathToFileURL(path.join(root, "renderer", "index.html")).href,
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  const { window } = dom;
  patchDialogPrototype(window);
  window.requestAnimationFrame = (fn) => setTimeout(fn, 0);
  window.cancelAnimationFrame = (id) => clearTimeout(id);
  window.IntersectionObserver = class {
    observe() {}
    disconnect() {}
  };
  window.ResizeObserver = class {
    observe() {}
    disconnect() {}
  };
  window.URL.createObjectURL = () => "blob:synthetic-preview";
  window.URL.revokeObjectURL = () => {};
  const ctx = dom.getInternalVMContext();
  Object.assign(ctx, {
    TextDecoder,
    TextEncoder,
    ReadableStream,
    structuredClone,
    Path2D: class { addPath() {} },
  });
  if (!window.crypto?.randomUUID) {
    Object.defineProperty(window, "crypto", { value: require("node:crypto").webcrypto, configurable: true });
  }
  return { dom, window, document: window.document, ctx };
}

function installMockMorrow(window, invokeImpl) {
  window.morrow = {
    on() { return () => {}; },
    invoke: invokeImpl,
  };
}

function bootAppInContext(ctx, window) {
  vm.runInContext(fs.readFileSync(path.join(root, "shared", "attachment-data-kind.js"), "utf8"), ctx);
  vm.runInContext(fs.readFileSync(path.join(root, "shared", "attachment-filename.js"), "utf8"), ctx);
  vm.runInContext(fs.readFileSync(path.join(root, "renderer", "image-preview.js"), "utf8"), ctx);
  vm.runInContext(loadAppJsWithoutAutoBoot(), ctx, { filename: "app.js" });
  vm.runInContext(`
    state.accounts = [
      { id: "acct-1", email: "one@example.invalid", platform: "imap", bodyEpoch: 0 },
      { id: "acct-2", email: "two@example.invalid", platform: "imap", bodyEpoch: 0 },
    ];
    state.accountId = "acct-1";
    state.folderId = "INBOX";
    $("attachment-preview").addEventListener("close", finishAttachmentPreview);
    $("attachment-preview-close").addEventListener("click", () => closeAttachmentPreview());
    showStatus = () => {};
    renderList = () => {};
  `, ctx);
  assert.ok(window.morrowImagePreview);
}

// ---------- Test 1 & 5: Save as ZIP null-id filtering + subject filename ----------
async function testSaveZipFiltersNullIdAndPassesSubjectFilename() {
  const { dom, window, ctx } = createIndexDom();
  try {
    const calls = [];
    installMockMorrow(window, async (channel, payload) => {
      calls.push({ channel, payload });
      return { success: true, data: {} };
    });
    bootAppInContext(ctx, window);
    ctx.__calls = calls;
    await vm.runInContext(`(async () => {
      const email1 = { id: "m1", accountId: "acct-1", subject: "Q4: Report / Final*?" };
      await saveAttachmentsZip(email1, [
        { id: "att-1", filename: "a.pdf" },
        { filename: "inline-missing-id.png" },
        { id: "", filename: "empty-id.txt" },
        { id: null, filename: "null-id.txt" },
        { id: "att-2", filename: "b.csv" },
      ]);
      await saveAttachmentsZip({ id: "m2", accountId: "acct-1", subject: "" }, [{ id: "att-3", filename: "c.pdf" }]);
      await saveAttachmentsZip({ id: "m3", accountId: "acct-1", subject: "CON" }, [{ id: "att-4", filename: "d.pdf" }]);
      await saveAttachmentsZip({ id: "m4", accountId: "acct-1", subject: "A".repeat(120) }, [{ id: "att-5", filename: "e.pdf" }]);
      await saveAttachmentsZip({ id: "m5", accountId: "acct-1", subject: "Only No ID" }, [{ filename: "no-id.png" }]);
      await saveAttachmentsZip({ id: "m6", accountId: "acct-1", subject: "CON.2026" }, [{ id: "att-6", filename: "f.pdf" }]);
    })()`, ctx);

    assert.equal(calls.length, 5, "all-missing-id email should not invoke ZIP download");
    assert.deepEqual([...calls[0].payload.attachmentIds], ["att-1", "att-2"], "null/empty attachment IDs must be filtered out");
    assert.equal(calls[0].payload.filename, "Q4 Report Final.zip");
    assert.equal(calls[1].payload.filename, "attachments.zip");
    assert.equal(calls[2].payload.filename, "attachments.zip");
    assert.equal(calls[3].payload.filename, "A".repeat(80) + ".zip");
    assert.equal(calls[4].payload.filename, "attachments.zip");
  } finally {
    dom.window.close();
  }
}

// ---------- Test 2: Corrupt PDF / page-1 paint failure clears & hides #attachment-preview-pages ----------
async function testPdfFailureClearsAndHidesPages() {
  for (const useBundle of [false, true]) {
    const { dom, window, document, ctx } = createIndexDom();
    try {
      const pages = document.getElementById("attachment-preview-pages");
      const stage = document.getElementById("attachment-preview-stage");
      Object.defineProperty(pages, "clientWidth", { value: 640, configurable: true });
      window.getComputedStyle = () => ({ paddingLeft: "0", paddingRight: "0" });
      window.HTMLCanvasElement.prototype.getContext = () => new Proxy(
        { save() { throw new Error("synthetic page-1 paint crash"); }, restore() {}, scale() {}, getTransform: () => ({ a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 }) },
        { get: (t, k) => (k in t ? t[k] : () => {}) },
      );

      if (useBundle) {
        vm.runInContext(`
          if (typeof Promise.withResolvers !== "function") {
            Object.defineProperty(Promise, "withResolvers", { configurable: true, writable: true, value: function () {
              let resolve, reject;
              const promise = new this((res, rej) => { resolve = res; reject = rej; });
              return { promise, resolve, reject };
            } });
          }
        `, ctx);
        vm.runInContext(fs.readFileSync(path.join(root, "renderer", "pdf-preview.bundle.js"), "utf8"), ctx, { filename: "pdf-preview.bundle.js" });
      } else {
        const getDocument = () => ({
          destroyed: false,
          destroy: () => Promise.resolve(),
          promise: Promise.resolve({
            numPages: 2,
            async getPage(n) {
              return {
                rotate: 0,
                getViewport: ({ scale }) => ({ width: 595 * scale, height: 842 * scale }),
                getTextContent: () => Promise.resolve({ items: [{ str: `Page ${n}`, hasEOL: false }] }),
                render: () => ({ promise: Promise.reject(new Error("synthetic page-1 paint fail")), cancel() {} }),
                cleanup() {},
              };
            },
          }),
        });
        Object.assign(ctx, { getDocument, PDFWorker: class {}, WorkerMessageHandler: {} });
        vm.runInContext(stripModuleImports(fs.readFileSync(path.join(root, "renderer", "pdf-preview.js"), "utf8")), ctx, { filename: "pdf-preview.js" });
      }

      pages.hidden = false;
      const data = useBundle ? syntheticPdfBytes(1) : Uint8Array.of(1);
      await assert.rejects(
        window.morrowPdf.render({ data, pages, stage, signal: new AbortController().signal }),
      );
      assert.equal(pages.hidden, true, `pdf-preview (${useBundle ? "bundle" : "source"}) must hide pages on page-1 failure`);
      assert.equal(pages.children.length, 0, `pdf-preview (${useBundle ? "bundle" : "source"}) must remove 8x11 placeholder canvas on failure`);
    } finally {
      dom.window.close();
    }
  }

  // Also test renderer/app.js previewAttachment catch branch
  const { dom, window, document, ctx } = createIndexDom();
  try {
    installMockMorrow(window, async (channel) => {
      if (channel === "mail:fetchAttachmentBytes") return { success: true, data: Uint8Array.from([37, 80, 68, 70]) };
      return { success: true, data: {} };
    });
    bootAppInContext(ctx, window);
    window.morrowPdf = {
      async render({ pages }) {
        const slot = document.createElement("div");
        const canvas = document.createElement("canvas");
        canvas.width = 8; canvas.height = 11;
        slot.appendChild(canvas);
        pages.appendChild(slot);
        throw new Error("corrupt pdf");
      },
    };
    const email = { id: "m-corrupt", accountId: "acct-1", from: "Ada <a@ex.invalid>", attachments: [{ id: "att-pdf", filename: "bad.pdf", mimeType: "application/pdf" }] };
    ctx.__corruptEmail = email;
    await vm.runInContext("previewAttachment(__corruptEmail, __corruptEmail.attachments[0])", ctx);
    const pages = document.getElementById("attachment-preview-pages");
    const status = document.getElementById("attachment-preview-status");
    assert.equal(pages.hidden, true, "app.js must hide #attachment-preview-pages on PDF render error");
    assert.equal(pages.children.length, 0, "app.js must clear placeholder canvas on PDF render error");
    assert.equal(status.hidden, false);
    assert.match(status.textContent, /This PDF could not be previewed/);
  } finally {
    dom.window.close();
  }
}

// ---------- Test 3: Message switch, accountId sync, and Agent Peek PDF isolation ----------
async function testPdfSyncAndPeekIsolation() {
  const { dom, window, document, ctx } = createIndexDom();
  try {
    let openResolve;
    installMockMorrow(window, async (channel, payload) => {
      if (channel === "mail:fetchAttachmentBytes") return { success: true, data: Uint8Array.from([37, 80, 68, 70]) };
      if (channel === "mail:openEmail") {
        return new Promise((resolve) => {
          openResolve = () => resolve({
            success: true,
            data: { email: { id: payload.emailId, accountId: payload.accountId || "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Opened", attachments: [] }, thread: [] },
          });
        });
      }
      return { success: true, data: true };
    });
    bootAppInContext(ctx, window);
    window.morrowPdf = {
      async render({ onFirstPage }) {
        onFirstPage?.();
      },
    };

    // 3a: Reader PDF preview closes immediately when openMessage starts switching to another email (even before mail:openEmail resolves)
    await vm.runInContext(`(async () => {
      const e1 = { id: "same-uid", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "One",
        attachments: [{ id: "pdf-1", filename: "doc.pdf", mimeType: "application/pdf" }] };
      const e2 = { id: "other-uid", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Two", attachments: [] };
      const e1OtherAcct = { id: "same-uid", accountId: "acct-2", folderId: "INBOX", bodyEpoch: 0, textBody: "Acct2", attachments: [] };
      state.email = e1;
      state.emails = [e1, e2, e1OtherAcct];
      renderReader(false);
      document.querySelector("#reader .attachment-name").click();
    })()`, ctx);
    await until(() => document.getElementById("attachment-preview").open && !document.getElementById("attachment-preview-save").hidden);

    // Same id, DIFFERENT accountId in syncAttachmentPreview -> MUST close!
    vm.runInContext(`syncAttachmentPreview({ id: "same-uid", accountId: "acct-2" })`, ctx);
    assert.equal(document.getElementById("attachment-preview").open, false, "syncAttachmentPreview must close when accountId differs even if email.id matches");

    // Reopen Reader PDF preview, then switch via openMessage("other-uid") BEFORE mail:openEmail resolves!
    await vm.runInContext(`(async () => {
      document.querySelector("#reader .attachment-name").click();
    })()`, ctx);
    await until(() => document.getElementById("attachment-preview").open);
    const opening = vm.runInContext(`openMessage("other-uid")`, ctx);
    assert.equal(document.getElementById("attachment-preview").open, false, "openMessage must close old Reader PDF preview immediately before mail:openEmail resolves");
    openResolve();
    await opening;

    // 3b: paintReaderPending with a different email also closes Reader PDF preview
    await vm.runInContext(`(async () => {
      const e1 = { id: "m1", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "One",
        attachments: [{ id: "pdf-1", filename: "doc.pdf", mimeType: "application/pdf" }] };
      state.email = e1;
      state.emails = [e1];
      renderReader(false);
      document.querySelector("#reader .attachment-name").click();
    })()`, ctx);
    await until(() => document.getElementById("attachment-preview").open);
    vm.runInContext(`paintReaderPending({ id: "m2", accountId: "acct-1", subject: "Next" })`, ctx);
    assert.equal(document.getElementById("attachment-preview").open, false, "paintReaderPending must close old Reader PDF preview when switching");

    // 3c: Agent Peek PDF preview MUST NOT be closed by main Reader redraw or openMessage!
    await vm.runInContext(`(async () => {
      const readerMsg = { id: "reader-msg", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Reader", attachments: [] };
      const peekMsg = { id: "peek-msg", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Peek",
        attachments: [{ id: "peek-pdf", filename: "peek.pdf", mimeType: "application/pdf" }] };
      state.email = readerMsg;
      state.emails = [readerMsg];
      renderReader(false);
      peekEmail = peekMsg;
      openDialog("agent-peek");
      paintPeek(peekMsg);
      document.querySelector("#agent-peek-body .attachment-name").click();
    })()`, ctx);
    await until(() => document.getElementById("attachment-preview").open);
    assert.equal(document.getElementById("attachment-preview-save").hidden, true, "Peek PDF keeps Save PDF as hidden");

    // Main reader background redraw + paintReaderPending + openMessage must preserve Peek PDF preview!
    vm.runInContext(`
      renderReader(false);
      paintReaderPending({ id: "bg-next", accountId: "acct-1", subject: "BG" });
    `, ctx);
    const bgOpen = vm.runInContext(`openMessage("bg-next")`, ctx);
    assert.equal(document.getElementById("attachment-preview").open, true, "Main Reader redraw/openMessage must not close Agent Peek PDF preview");
    openResolve();
    await bgOpen;

    // Switching Peek to a different message SHOULD close Peek PDF preview.
    vm.runInContext(`
      peekEmail = { id: "peek-other", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Other", attachments: [] };
      paintPeek(peekEmail);
    `, ctx);
    assert.equal(document.getElementById("attachment-preview").open, false, "Switching Peek email closes Peek PDF preview");
  } finally {
    dom.window.close();
  }
}

// ---------- Test 4: Windows preload 4 KiB large-payload allowlist ----------
async function testWindowsPreloadLargeAttachmentChannels() {
  const calls = [];
  const preload = ["rust/desktop-fixture/events.js", "rust/desktop-windows/src/preload.js"]
    .map((file) => fs.readFileSync(path.join(root, file), "utf8")).join("\n");
  const win = {
    location: { href: "https://morrow.localhost/renderer/index.html" },
    top: null,
    addEventListener() {},
    ipc: {
      postMessage(message) {
        const [id, body] = JSON.parse(message);
        const request = typeof body === "string" ? JSON.parse(body) : body;
        calls.push({ id, ...request });
        if (id) win.__morrowFixtureReply(id, { value: { success: true, data: {} } });
      },
    },
  };
  win.top = win;
  vm.runInNewContext(preload, {
    window: win,
    location: win.location,
    TextEncoder,
    reportError: assert.fail,
  });

  const largePayload = { emailId: "m1", attachmentId: "x".repeat(6000), filename: "y".repeat(300) };
  for (const channel of [
    "mail:attachmentSaveList",
    "mail:downloadAttachment",
    "mail:fetchAttachmentBytes",
    "mail:previewAttachmentData",
    "mail:openAttachmentExternally",
  ]) {
    await win.morrow.invoke(channel, largePayload);
    const posted = calls.pop();
    assert.equal(posted?.channel, channel, `${channel} should pass Windows preload >4KiB guard`);
  }
  await assert.rejects(win.morrow.invoke("mail:getSyncStatus", largePayload), /Invalid bridge request/);
}

// ---------- Test 6: Lazy PDF full-text extraction on Find ----------
async function testPdfLazyTextExtraction() {
  for (const useBundle of [false, true]) {
    const dom = new JSDOM(
      '<!doctype html><html><body><div id="wrap"><div id="stage"><div id="pages"></div></div></div></body></html>',
      { url: pathToFileURL(path.join(root, "renderer", "index.html")).href, runScripts: "outside-only", pretendToBeVisual: true },
    );
    try {
      const { window } = dom;
      const { document } = window;
      window.requestAnimationFrame = (fn) => setTimeout(fn, 0);
      window.cancelAnimationFrame = (id) => clearTimeout(id);
      window.getComputedStyle = () => ({ paddingLeft: "0", paddingRight: "0" });
      window.IntersectionObserver = class { observe() {} disconnect() {} };
      window.ResizeObserver = class { observe() {} disconnect() {} };
      const pages = document.getElementById("pages");
      const stage = document.getElementById("stage");
      Object.defineProperty(pages, "clientWidth", { value: 880, configurable: true });
      window.HTMLCanvasElement.prototype.getContext = () => new Proxy(
        { save() {}, restore() {}, scale() {}, getTransform: () => ({ a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 }), measureText: () => ({ width: 10 }) },
        { get: (t, k) => (k in t ? t[k] : () => {}) },
      );

      const textExtractedPages = [];
      const ctx = dom.getInternalVMContext();
      Object.assign(ctx, { TextDecoder, TextEncoder, ReadableStream, structuredClone, Path2D: class { addPath() {} } });

      if (useBundle) {
        vm.runInContext(`
          if (typeof Promise.withResolvers !== "function") {
            Object.defineProperty(Promise, "withResolvers", { configurable: true, writable: true, value: function () {
              let resolve, reject;
              const promise = new this((res, rej) => { resolve = res; reject = rej; });
              return { promise, resolve, reject };
            } });
          }
        `, ctx);
        vm.runInContext(fs.readFileSync(path.join(root, "renderer", "pdf-preview.bundle.js"), "utf8"), ctx, { filename: "pdf-preview.bundle.js" });
      } else {
        const getDocument = () => ({
          destroyed: false,
          destroy: () => Promise.resolve(),
          promise: Promise.resolve({
            numPages: 10,
            async getPage(number) {
              return {
                rotate: 0,
                getViewport: ({ scale }) => ({ width: 595 * scale, height: 842 * scale }),
                getTextContent: async () => {
                  textExtractedPages.push(number);
                  return { items: [{ str: `Page ${number} content`, hasEOL: false }] };
                },
                render: () => ({ promise: Promise.resolve(), cancel() {} }),
                cleanup() {},
              };
            },
          }),
        });
        Object.assign(ctx, { getDocument, PDFWorker: class {}, WorkerMessageHandler: {} });
        vm.runInContext(stripModuleImports(fs.readFileSync(path.join(root, "renderer", "pdf-preview.js"), "utf8")), ctx, { filename: "pdf-preview.js" });
      }

      const controller = new AbortController();
      const data = useBundle ? syntheticPdfBytes(10, 595, 842, (n) => `Page ${n} content`) : Uint8Array.of(1);
      await window.morrowPdf.render({ data, pages, stage, signal: controller.signal });
      await until(() => pages.children.length === 10, 4000, "all 10 page slots admitted");
      await tick(25);

      if (!useBundle) {
        assert.deepEqual(textExtractedPages, [1], "opening 10-page PDF must only extract page 1 initially");
      } else {
        assert.match(pages.children[0].textContent, /Page 1 content/);
        assert.equal(pages.children[8].textContent, "", "page 9 text stays unextracted before Find");
      }

      const searchForm = document.querySelector('.pdf-preview-controls form[aria-label="Find in PDF"]');
      const query = searchForm.querySelector('input[type="search"]');
      const result = document.querySelector(".pdf-preview-controls .pdf-preview-result");
      query.value = "Page 9";
      searchForm.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
      await until(() => result.textContent.startsWith("Match 1 of 1 on page 9"), 4000, "Find locates page 9 on demand");

      if (!useBundle) {
        assert.equal(textExtractedPages.length, 10, "Find extracts pages 2..10 on demand");
        query.value = "Page 5";
        searchForm.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
        await until(() => result.textContent.startsWith("Match 1 of 1 on page 5"), 4000, "Second Find uses cached text");
        assert.equal(textExtractedPages.length, 10, "Second Find makes zero extra getTextContent calls");
      } else {
        assert.match(pages.children[8].textContent, /Page 9 content/);
      }
      controller.abort();
    } finally {
      dom.window.close();
    }
  }
}

// ---------- Test 7: Image preview zoom shortcuts work immediately on dialog open ----------
async function testImageZoomShortcutsOnOpen() {
  const { dom, window, document, ctx } = createIndexDom();
  try {
    installMockMorrow(window, async (channel) => {
      if (channel === "mail:fetchAttachmentBytes") {
        return { success: true, data: Uint8Array.from([137, 80, 78, 71]) };
      }
      return { success: true, data: {} };
    });
    bootAppInContext(ctx, window);

    const dialog = document.getElementById("attachment-preview");
    const stage = document.getElementById("attachment-preview-stage");
    const img = document.getElementById("attachment-preview-image");
    const closeBtn = document.getElementById("attachment-preview-close");
    const zoomOut = dialog.querySelector("[data-image-zoom]");

    Object.defineProperty(stage, "clientWidth", { value: 400, configurable: true });
    Object.defineProperty(stage, "clientHeight", { value: 400, configurable: true });
    Object.defineProperty(img, "naturalWidth", { value: 800, configurable: true });
    Object.defineProperty(img, "naturalHeight", { value: 800, configurable: true });
    img.decode = async () => {};
    img.getBoundingClientRect = () => ({ left: 0, top: 0, width: 400, height: 400 });
    stage.getBoundingClientRect = () => ({ left: 0, top: 0, width: 400, height: 400 });

    await vm.runInContext(`(async () => {
      const email = { id: "img-mail", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0,
        attachments: [{ id: "img-1", filename: "photo.png", mimeType: "image/png" }] };
      state.email = email;
      await previewAttachment(email, email.attachments[0], null, null, { imageOwner: () => state.email });
    })()`, ctx);

    assert.equal(dialog.open, true);
    assert.equal(document.activeElement, closeBtn, "initial focus rests on Close button");
    assert.match(zoomOut.textContent, /^Fit · /);

    const sendKey = (target, key) => {
      const ev = new window.KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
      target.dispatchEvent(ev);
      return ev;
    };

    const plusEv = sendKey(closeBtn, "+");
    assert.equal(plusEv.defaultPrevented, true, "+ shortcut works with focus on Close button");
    assert.doesNotMatch(zoomOut.textContent, /^Fit/, "+ switches from Fit to manual zoom");

    const actualEv = sendKey(closeBtn, "1");
    assert.equal(actualEv.defaultPrevented, true, "1 shortcut works with focus on Close button");
    assert.equal(zoomOut.textContent, "100%");

    const fitEv = sendKey(closeBtn, "0");
    assert.equal(fitEv.defaultPrevented, true, "0 shortcut works with focus on Close button");
    assert.match(zoomOut.textContent, /^Fit · /);

    // Arrow keys still stay scoped to stage (do not hijack button focus), and text inputs are never intercepted.
    const arrowOnClose = sendKey(closeBtn, "ArrowRight");
    assert.equal(arrowOnClose.defaultPrevented, false);

    const input = document.createElement("input");
    input.type = "text";
    dialog.appendChild(input);
    input.focus();
    const zoomBefore = zoomOut.textContent;
    const plusInInput = sendKey(input, "+");
    assert.equal(plusInInput.defaultPrevented, false, "text input must not trigger zoom shortcut");
    assert.equal(zoomOut.textContent, zoomBefore);
  } finally {
    dom.window.close();
  }
}

async function runCdp() {
  const chromePath = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
  if (!fs.existsSync(chromePath)) throw new Error("Google Chrome not found for --cdp");
  const server = http.createServer((req, res) => {
    if (req.url === "/favicon.ico") { res.writeHead(204).end(); return; }
    const file = path.resolve(root, "." + req.url.split("?")[0]);
    if (!file.startsWith(root + path.sep)) { res.writeHead(403).end(); return; }
    try {
      let body = fs.readFileSync(file);
      if (file.endsWith("/renderer/app.js")) body = body.toString().replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
      res.setHeader("Content-Type", file.endsWith(".js") ? "text/javascript; charset=utf-8" : file.endsWith(".css") ? "text/css; charset=utf-8" : "text/html; charset=utf-8");
      res.end(body);
    } catch { res.writeHead(404).end(); }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-r15-w1a-cdp-"));
  const chrome = spawn(chromePath, [
    "--headless=new",
    "--remote-debugging-port=0",
    `--user-data-dir=${userDataDir}`,
    "--no-first-run",
    "--no-default-browser-check",
    "about:blank",
  ], { stdio: ["ignore", "ignore", "pipe"] });
  let ws;
  try {
    const port = await new Promise((resolve, reject) => {
      let errBuf = "";
      const timer = setTimeout(() => reject(new Error("Chrome CDP startup timeout: " + errBuf)), 10000);
      chrome.stderr.on("data", (chunk) => {
        errBuf += chunk.toString();
        const m = errBuf.match(/DevTools listening on ws:\/\/127\.0\.0\.1:(\d+)\//);
        if (m) { clearTimeout(timer); resolve(Number(m[1])); }
      });
    });
    const pages = await fetch(`http://127.0.0.1:${port}/json/list`).then((r) => r.json());
    ws = new WebSocket(pages[0].webSocketDebuggerUrl);
    await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = reject; });
    let nextId = 1;
    const inflight = new Map();
    ws.onmessage = (ev) => {
      const msg = JSON.parse(ev.data);
      if (msg.id && inflight.has(msg.id)) {
        const { resolve, reject } = inflight.get(msg.id);
        inflight.delete(msg.id);
        if (msg.error) reject(new Error(msg.error.message));
        else resolve(msg.result);
      }
    };
    const cdp = (method, params = {}) => new Promise((resolve, reject) => {
      const id = nextId++;
      inflight.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
    await cdp("Page.enable");
    await cdp("Runtime.enable");
    const pdfB64 = Buffer.from(syntheticPdfBytes(4, 595, 842, (n) => `Real Chrome Page ${n}`)).toString("base64");
    const pngB64 = "iVBORw0KGgoAAAANSUhEUgAAAAoAAAAKCAYAAACNMs+9AAAAFElEQVR42mP8z8BQz0AEYBxVSF+FABJADveWkH6oAAAAAElFTkSuQmCC";
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        const pdfBytes = Uint8Array.from(atob("${pdfB64}"), c => c.charCodeAt(0));
        const pngBytes = Uint8Array.from(atob("${pngB64}"), c => c.charCodeAt(0));
        window.__cdpRequests = [];
        window.__releaseOpen = null;
        window.morrow = {
          on() { return () => {}; },
          async invoke(channel, payload) {
            window.__cdpRequests.push({ channel, payload });
            if (channel === "mail:fetchAttachmentBytes") {
              return { success: true, data: payload.attachmentId === "att-img" ? pngBytes : payload.attachmentId === "att-bad" ? Uint8Array.from([1,2,3]) : pdfBytes };
            }
            if (channel === "mail:openEmail") {
              return new Promise(resolve => {
                window.__releaseOpen = () => resolve({ success: true, data: { email: { id: payload.emailId, accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Next", attachments: [] }, thread: [] } });
              });
            }
            return { success: true, data: {} };
          },
        };
      })()`,
    });
    const evalJs = async (expression) => {
      const res = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
      if (res.exceptionDetails) throw new Error(res.exceptionDetails.exception?.description || "CDP eval failed");
      return res.result?.value;
    };

    const url = `http://127.0.0.1:${server.address().port}/renderer/index.html`;
    await cdp("Page.navigate", { url });
    for (let i = 0; i < 100; i++) {
      if (await evalJs("document.readyState === 'complete' && typeof wire === 'function'")) break;
      await tick(25);
    }

    const cdpResult = await evalJs(`(async () => {
      const requests = window.__cdpRequests;
      wire();
      state.accounts = [{ id: "acct-1", email: "cdp@example.invalid", platform: "imap", bodyEpoch: 0 }];
      state.accountId = "acct-1";
      state.folderId = "INBOX";
      const e1 = {
        id: "m1", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, subject: "Budget: Q4/2026",
        from: "cdp@example.invalid", textBody: "Body",
        attachments: [
          { id: "att-img", filename: "shot.png", mimeType: "image/png" },
          { id: "att-pdf", filename: "report.pdf", mimeType: "application/pdf" },
          { id: "att-bad", filename: "bad.pdf", mimeType: "application/pdf" },
          { filename: "inline.png" },
        ],
      };
      state.email = e1;
      state.emails = [e1];
      renderReader(false);

      // 1+5. Save as ZIP filters missing id and sets subject filename
      document.querySelector("#reader .attachment-zip").click();
      await new Promise(r => setTimeout(r, 20));
      const zipCall = requests.find(r => r.channel === "mail:downloadAttachmentsZip")?.payload;

      // 7. Image preview opens -> close button has focus -> "+" and "1" zoom immediately
      await previewAttachment(e1, e1.attachments[0], null, null, { imageOwner: () => state.email });
      const closeBtn = $("attachment-preview-close");
      const zoomEl = document.querySelector("[data-image-zoom]");
      const beforeZoom = zoomEl.textContent;
      document.activeElement.dispatchEvent(new KeyboardEvent("keydown", { key: "+", bubbles: true, cancelable: true }));
      const afterPlus = zoomEl.textContent;
      document.activeElement.dispatchEvent(new KeyboardEvent("keydown", { key: "1", bubbles: true, cancelable: true }));
      const afterOne = zoomEl.textContent;
      closeAttachmentPreview();

      // 2. Corrupt PDF hides & clears pages
      await previewAttachment(e1, e1.attachments[2]).catch(() => {});
      const badPagesHidden = $("attachment-preview-pages").hidden;
      const badPagesChildren = $("attachment-preview-pages").children.length;
      closeAttachmentPreview();

      // 6+3. Real 4-page PDF renders page 1, pages 4 text is lazy until Find, then openMessage closes preview immediately
      await previewAttachment(e1, e1.attachments[1], null, null, { isCurrent: () => true, save: async () => {} });
      await new Promise(r => {
        const check = () => ($("attachment-preview-pages").children.length === 4 ? r() : setTimeout(check, 10));
        check();
      });
      const lazyPage4BeforeFind = $("attachment-preview-pages").children[3].textContent;
      const searchInput = document.querySelector('.pdf-preview-controls input[type="search"]');
      searchInput.value = "Page 4";
      searchInput.form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      await new Promise(r => {
        const check = () => (document.querySelector(".pdf-preview-controls .pdf-preview-result").textContent.startsWith("Match 1 of 1 on page 4") ? r() : setTimeout(check, 10));
        check();
      });
      const page4AfterFind = $("attachment-preview-pages").children[3].textContent;
      const openPromise = openMessage("m2");
      const closedImmediatelyOnSwitch = !$("attachment-preview").open;
      window.__releaseOpen();
      await openPromise;

      return { zipCall, beforeZoom, afterPlus, afterOne, badPagesHidden, badPagesChildren, lazyPage4BeforeFind, page4AfterFind, closedImmediatelyOnSwitch, closeBtnId: closeBtn.id };
    })()`);

    assert.deepEqual(cdpResult.zipCall.attachmentIds, ["att-img", "att-pdf", "att-bad"]);
    assert.equal(cdpResult.zipCall.filename, "Budget Q4 2026.zip");
    assert.match(cdpResult.beforeZoom, /^Fit · /);
    assert.notEqual(cdpResult.afterPlus, cdpResult.beforeZoom);
    assert.equal(cdpResult.afterOne, "100%");
    assert.equal(cdpResult.badPagesHidden, true);
    assert.equal(cdpResult.badPagesChildren, 0);
    assert.equal(cdpResult.lazyPage4BeforeFind, "");
    assert.match(cdpResult.page4AfterFind, /Real Chrome Page 4/);
    assert.equal(cdpResult.closedImmediatelyOnSwitch, true);
    console.log("r15-w1a-cdp-ok: real Headless Chrome verified ZIP filter+filename, image zoom shortcuts, corrupt PDF hide, lazy PDF text, and immediate close on message switch");
  } finally {
    try { ws?.close(); } catch {}
    chrome.kill("SIGKILL");
    fs.rmSync(userDataDir, { recursive: true, force: true });
    await new Promise((resolve) => server.close(resolve));
  }
}

async function testPeekMultiImageNextPreservesIsPeek() {
  const { dom, window, document, ctx } = createIndexDom();
  try {
    let openResolve;
    installMockMorrow(window, async (channel, payload) => {
      if (channel === "mail:fetchAttachmentBytes") {
        return { success: true, data: Uint8Array.from([137, 80, 78, 71]) };
      }
      if (channel === "mail:openEmail") {
        return new Promise((resolve) => {
          openResolve = () => resolve({
            success: true,
            data: { email: { id: payload.emailId, accountId: payload.accountId || "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Next", attachments: [] }, thread: [] },
          });
        });
      }
      return { success: true, data: true };
    });
    bootAppInContext(ctx, window);
    const dialog = document.getElementById("attachment-preview");
    const stage = document.getElementById("attachment-preview-stage");
    const img = document.getElementById("attachment-preview-image");
    const nextBtn = dialog.querySelector("[data-image-next]");
    const countEl = dialog.querySelector("[data-image-count]");
    Object.defineProperty(stage, "clientWidth", { value: 400, configurable: true });
    Object.defineProperty(stage, "clientHeight", { value: 400, configurable: true });
    Object.defineProperty(img, "naturalWidth", { value: 400, configurable: true });
    Object.defineProperty(img, "naturalHeight", { value: 300, configurable: true });
    img.decode = async () => {};
    img.getBoundingClientRect = () => ({ left: 0, top: 0, width: 400, height: 300 });
    stage.getBoundingClientRect = () => ({ left: 0, top: 0, width: 400, height: 400 });

    await vm.runInContext(`(async () => {
      const readerMsg = { id: "reader-img-msg", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Reader", attachments: [] };
      const peekMsg = {
        id: "peek-img-msg", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Peek",
        attachments: [
          { id: "p-img-1", filename: "one.png", mimeType: "image/png" },
          { id: "p-img-2", filename: "two.png", mimeType: "image/png" },
        ],
      };
      state.email = readerMsg;
      state.emails = [readerMsg];
      renderReader(false);
      peekEmail = peekMsg;
      openDialog("agent-peek");
      paintPeek(peekMsg);
      document.querySelector("#agent-peek-body .attachment-name").click();
    })()`, ctx);
    await until(() => dialog.open && countEl.textContent.includes("Image 1 of 2"));
    assert.equal(vm.runInContext("attachmentPreviewFromPeek", ctx), true);

    nextBtn.click();
    await until(() => countEl.textContent.includes("Image 2 of 2") && vm.runInContext("attachmentPreviewFileId", ctx) === "p-img-2");
    assert.equal(vm.runInContext("attachmentPreviewFromPeek", ctx), true, "Next image from Peek must retain attachmentPreviewFromPeek=true");

    // Main Reader redraw / openMessage must NOT close Peek image 2 preview.
    vm.runInContext(`
      renderReader(false);
      paintReaderPending({ id: "reader-next", accountId: "acct-1", subject: "Next" });
    `, ctx);
    const opening = vm.runInContext(`openMessage("reader-next")`, ctx);
    assert.equal(dialog.open, true, "Main Reader navigation must not close Peek multi-image preview after Next");
    openResolve();
    await opening;

    // Switching Peek to another email closes Peek image 2 preview.
    vm.runInContext(`
      peekEmail = { id: "peek-other", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Other", attachments: [] };
      paintPeek(peekEmail);
    `, ctx);
    assert.equal(dialog.open, false, "paintPeek on another email closes Peek multi-image preview after Next");

    // Reopen Peek image 1 -> Next -> image 2, then invalidatePeek closes it.
    await vm.runInContext(`(async () => {
      const peekMsg = {
        id: "peek-img-msg-2", accountId: "acct-1", folderId: "INBOX", bodyEpoch: 0, textBody: "Peek 2",
        attachments: [
          { id: "p2-img-1", filename: "a.png", mimeType: "image/png" },
          { id: "p2-img-2", filename: "b.png", mimeType: "image/png" },
        ],
      };
      peekEmail = peekMsg;
      paintPeek(peekMsg);
      document.querySelector("#agent-peek-body .attachment-name").click();
    })()`, ctx);
    await until(() => dialog.open && countEl.textContent.includes("Image 1 of 2"));
    nextBtn.click();
    await until(() => countEl.textContent.includes("Image 2 of 2") && vm.runInContext("attachmentPreviewFileId", ctx) === "p2-img-2");
    vm.runInContext("invalidatePeek()", ctx);
    assert.equal(dialog.open, false, "invalidatePeek closes Peek multi-image preview after Next");
  } finally {
    dom.window.close();
  }
}

async function testAbortedPdfLateRejectionDoesNotClearNewPdf() {
  const { dom, window, document, ctx } = createIndexDom();
  try {
    const pages = document.getElementById("attachment-preview-pages");
    const stage = document.getElementById("attachment-preview-stage");
    Object.defineProperty(pages, "clientWidth", { value: 640, configurable: true });
    window.getComputedStyle = () => ({ paddingLeft: "0", paddingRight: "0" });
    window.HTMLCanvasElement.prototype.getContext = () => new Proxy(
      { save() {}, restore() {}, scale() {}, getTransform: () => ({ a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 }) },
      { get: (t, k) => (k in t ? t[k] : () => {}) },
    );

    let rejectFirst;
    let call = 0;
    const getDocument = () => {
      call += 1;
      if (call === 1) {
        return {
          destroyed: false,
          destroy: () => Promise.resolve(),
          promise: new Promise((_, reject) => { rejectFirst = reject; }),
        };
      }
      return {
        destroyed: false,
        destroy: () => Promise.resolve(),
        promise: Promise.resolve({
          numPages: 1,
          async getPage() {
            return {
              rotate: 0,
              getViewport: ({ scale }) => ({ width: 595 * scale, height: 842 * scale }),
              getTextContent: async () => ({ items: [{ str: "New PDF", hasEOL: false }] }),
              render: () => ({ promise: Promise.resolve(), cancel() {} }),
              cleanup() {},
            };
          },
        }),
      };
    };
    Object.assign(ctx, { getDocument, PDFWorker: class {}, WorkerMessageHandler: {} });
    vm.runInContext(stripModuleImports(fs.readFileSync(path.join(root, "renderer", "pdf-preview.js"), "utf8")), ctx, { filename: "pdf-preview.js" });

    const c1 = new AbortController();
    const firstRender = window.morrowPdf.render({ data: Uint8Array.of(1), pages, stage, signal: c1.signal });
    await tick(10);
    c1.abort();

    const c2 = new AbortController();
    pages.hidden = false;
    await window.morrowPdf.render({
      data: Uint8Array.of(2),
      pages,
      stage,
      signal: c2.signal,
      onFirstPage: () => { pages.classList.add("is-revealed"); },
    });
    assert.equal(pages.hidden, false);
    assert.equal(pages.children.length, 1);
    assert.equal(pages.classList.contains("is-revealed"), true);

    rejectFirst(new Error("late aborted failure"));
    await assert.rejects(firstRender, /late aborted failure/);
    assert.equal(pages.hidden, false, "late rejection from aborted PDF must not hide active PDF");
    assert.equal(pages.children.length, 1, "late rejection from aborted PDF must not clear active PDF slots");
    assert.equal(pages.classList.contains("is-revealed"), true, "late rejection from aborted PDF must not remove is-revealed");
    c2.abort();
  } finally {
    dom.window.close();
  }
}

async function testVisiblePdfPageExtractsSrTextOnDemand() {
  const { dom, window, document, ctx } = createIndexDom();
  try {
    const pages = document.getElementById("attachment-preview-pages");
    const stage = document.getElementById("attachment-preview-stage");
    Object.defineProperty(pages, "clientWidth", { value: 640, configurable: true });
    window.getComputedStyle = () => ({ paddingLeft: "0", paddingRight: "0" });
    window.HTMLCanvasElement.prototype.getContext = () => new Proxy(
      { save() {}, restore() {}, scale() {}, getTransform: () => ({ a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 }) },
      { get: (t, k) => (k in t ? t[k] : () => {}) },
    );
    const observers = [];
    window.IntersectionObserver = class {
      constructor(cb) { this.cb = cb; observers.push(this); }
      observe() {}
      disconnect() {}
      emit(target, isIntersecting) { this.cb([{ target, isIntersecting }]); }
    };

    const extracted = [];
    const getDocument = () => ({
      destroyed: false,
      destroy: () => Promise.resolve(),
      promise: Promise.resolve({
        numPages: 3,
        async getPage(number) {
          return {
            rotate: 0,
            getViewport: ({ scale }) => ({ width: 595 * scale, height: 842 * scale }),
            getTextContent: async () => {
              extracted.push(number);
              return { items: [{ str: `Visible Page ${number}`, hasEOL: false }] };
            },
            render: () => ({ promise: Promise.resolve(), cancel() {} }),
            cleanup() {},
          };
        },
      }),
    });
    Object.assign(ctx, { getDocument, PDFWorker: class {}, WorkerMessageHandler: {} });
    vm.runInContext(stripModuleImports(fs.readFileSync(path.join(root, "renderer", "pdf-preview.js"), "utf8")), ctx, { filename: "pdf-preview.js" });

    const controller = new AbortController();
    await window.morrowPdf.render({ data: Uint8Array.of(1), pages, stage, signal: controller.signal });
    await until(() => pages.children.length === 3, 4000, "3 slots admitted");
    await tick(15);
    assert.deepEqual(extracted, [1], "offscreen pages stay unextracted initially");
    assert.equal(pages.children[1].textContent, "");
    assert.equal(pages.children[2].textContent, "");

    observers[0].emit(pages.children[1], true);
    await until(() => /Visible Page 2/.test(pages.children[1].textContent), 4000, "intersecting page 2 extracts SR text");
    assert.deepEqual(extracted, [1, 2], "offscreen page 3 remains unextracted");
    assert.equal(pages.children[2].textContent, "");

    const navForm = document.querySelector(".pdf-preview-controls form");
    const pageInput = navForm.querySelector('input[type="text"], input:not([type]), input[aria-label*="Page" i]') || navForm.querySelector("input");
    pageInput.value = "3";
    navForm.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
    await until(() => /Visible Page 3/.test(pages.children[2].textContent), 4000, "go(3) extracts SR text for jumped-to page");
    assert.deepEqual(extracted, [1, 2, 3]);
    controller.abort();
  } finally {
    dom.window.close();
  }
}

async function run() {
  await testSaveZipFiltersNullIdAndPassesSubjectFilename();
  await testPdfFailureClearsAndHidesPages();
  await testPdfSyncAndPeekIsolation();
  await testPeekMultiImageNextPreservesIsPeek();
  await testAbortedPdfLateRejectionDoesNotClearNewPdf();
  await testVisiblePdfPageExtractsSrTextOnDemand();
  await testWindowsPreloadLargeAttachmentChannels();
  await testPdfLazyTextExtraction();
  await testImageZoomShortcutsOnOpen();
  if (process.argv.includes("--cdp")) await runCdp();
  console.log("r15-w1a-attachment-preview-ux-ok: all 7 R15-W1a fixes & UX improvements verified");
}

module.exports = {
  run,
  testSaveZipFiltersNullIdAndPassesSubjectFilename,
  testPdfFailureClearsAndHidesPages,
  testPdfSyncAndPeekIsolation,
  testPeekMultiImageNextPreservesIsPeek,
  testAbortedPdfLateRejectionDoesNotClearNewPdf,
  testVisiblePdfPageExtractsSrTextOnDemand,
  testWindowsPreloadLargeAttachmentChannels,
  testPdfLazyTextExtraction,
  testImageZoomShortcutsOnOpen,
};
if (require.main === module) {
  run().catch((error) => {
    console.error(error);
    process.exitCode = 1;
  });
}
