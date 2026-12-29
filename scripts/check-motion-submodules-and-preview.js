"use strict";

// Regressions for Slice 1 (UI-MOTION-1):
// 1. motion-ui.js primitives: menuIn opacity+spring, swapContent rapid cancel & reduced-motion short-circuit,
//    openModal/closeModal open-close-reopen race, double close dedup, external close, and reduced-motion immediate close.
// 2. All 10 submodule <dialog>s + standalone spinners (#blocked-senders-list, #timeline-candidates, #timeline-busy, #templates-list).
// 3. Real headless Chromium verification of sub-module modal insert/focus flows, receipt-pdf-preview #stage centre-centre spinner,
//    ai-setup.html button micro-transitions & reduced-motion, and 0 CSP/console/page errors.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const vm = require("node:vm");
const { pathToFileURL } = require("node:url");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");
const rendererRoot = path.join(root, "renderer");
const tick = (ms = 0) => new Promise(resolve => setTimeout(resolve, ms));

const { resolveChromiumExecutable } = require("./lib/test-chromium");

function resolvePlaywright() {
  for (const candidate of [process.env.MORROW_PLAYWRIGHT_MODULE, "playwright"].filter(Boolean)) {
    try {
      return require(candidate);
    } catch { /* try next */ }
  }
  return null;
}

function syntheticPdfBytes(pageCount, width, height, labelText) {
  const objects = [];
  const add = body => {
    objects.push(body);
    return objects.length;
  };
  const catalogId = add("");
  const pagesId = add("");
  const fontId = add("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
  const kids = [];
  for (let i = 1; i <= pageCount; i += 1) {
    const streamText = `BT /F1 18 Tf 48 ${Math.max(24, height - 48)} Td (${labelText} ${i}) Tj ET`;
    const contentId = add(`<< /Length ${Buffer.byteLength(streamText, "ascii")} >>\nstream\n${streamText}\nendstream`);
    const pageId = add(`<< /Type /Page /Parent ${pagesId} 0 R /MediaBox [0 0 ${width} ${height}] /Resources << /Font << /F1 ${fontId} 0 R >> >> /Contents ${contentId} 0 R >>`);
    kids.push(`${pageId} 0 R`);
  }
  objects[catalogId - 1] = `<< /Type /Catalog /Pages ${pagesId} 0 R >>`;
  objects[pagesId - 1] = `<< /Type /Pages /Count ${pageCount} /Kids [ ${kids.join(" ")} ] >>`;

  let pdf = "%PDF-1.4\n";
  const offsets = [0];
  for (let i = 0; i < objects.length; i += 1) {
    offsets.push(Buffer.byteLength(pdf, "ascii"));
    pdf += `${i + 1} 0 obj\n${objects[i]}\nendobj\n`;
  }
  const xrefOffset = Buffer.byteLength(pdf, "ascii");
  pdf += `xref\n0 ${objects.length + 1}\n0000000000 65535 f \n`;
  for (let i = 1; i <= objects.length; i += 1) {
    pdf += `${String(offsets[i]).padStart(10, "0")} 00000 n \n`;
  }
  pdf += `trailer\n<< /Size ${objects.length + 1} /Root ${catalogId} 0 R >>\nstartxref\n${xrefOffset}\n%%EOF\n`;
  return Buffer.from(pdf, "ascii");
}

function createMotionDom({ reducedMotion = false, hidden = false } = {}) {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "https://fixture.invalid/",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  const { window } = dom;
  const { document } = window;
  let reduced = !!reducedMotion;
  const listeners = new Set();
  const animationCalls = [];
  const activeAnimations = new WeakMap();

  window.matchMedia = query => ({
    get matches() {
      return query.includes("prefers-reduced-motion") ? reduced : false;
    },
    media: query,
    addEventListener: (_type, fn) => listeners.add(fn),
    removeEventListener: (_type, fn) => listeners.delete(fn),
    addListener: fn => listeners.add(fn),
    removeListener: fn => listeners.delete(fn),
  });
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
  window.requestAnimationFrame = fn => setTimeout(fn, 0);
  window.cancelAnimationFrame = id => clearTimeout(id);

  window.Element.prototype.animate = function (keyframes, options = {}) {
    let resolveFinished;
    let rejectFinished;
    const finished = new Promise((res, rej) => {
      resolveFinished = res;
      rejectFinished = rej;
    });
    finished.catch(() => {});
    const durationMs = Math.max(10, Number(options.duration) || 35);
    let settled = false;
    const rec = {
      target: this,
      keyframes,
      options,
      finished,
      cancelled: false,
      timer: null,
      cancel: () => {
        if (settled) return;
        settled = true;
        rec.cancelled = true;
        clearTimeout(rec.timer);
        const list = activeAnimations.get(this) || [];
        const idx = list.indexOf(rec);
        if (idx >= 0) list.splice(idx, 1);
        rejectFinished(new Error("AbortError"));
      },
    };
    rec.timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      const list = activeAnimations.get(this) || [];
      const idx = list.indexOf(rec);
      if (idx >= 0) list.splice(idx, 1);
      resolveFinished();
    }, durationMs);
    const list = activeAnimations.get(this) || [];
    list.push(rec);
    activeAnimations.set(this, list);
    animationCalls.push(rec);
    return rec;
  };
  window.Element.prototype.getAnimations = function () {
    return (activeAnimations.get(this) || []).slice();
  };

  window.HTMLDialogElement.prototype.showModal = function () {
    this.setAttribute("open", "");
  };
  window.HTMLDialogElement.prototype.close = function () {
    this.removeAttribute("open");
    this.dispatchEvent(new window.Event("close"));
  };

  const ctx = dom.getInternalVMContext();
  vm.runInContext(fs.readFileSync(path.join(rendererRoot, "motion.bundle.js"), "utf8"), ctx);

  return {
    dom,
    window,
    document,
    animationCalls,
    setReducedMotion(next) {
      reduced = !!next;
      for (const fn of listeners) fn({ matches: reduced });
    },
    close: () => dom.window.close(),
  };
}

async function testMotionPrimitivesJsdom() {
  const src = fs.readFileSync(path.join(rendererRoot, "motion-ui.js"), "utf8");
  const bundle = fs.readFileSync(path.join(rendererRoot, "motion.bundle.js"), "utf8");
  for (const sym of ["openModal", "closeModal", "swapContent", "menuIn", "dialogIn", "dialogOut"]) {
    assert.ok(src.includes(sym), `motion-ui.js missing ${sym}`);
    assert.ok(bundle.includes(sym), `motion.bundle.js missing ${sym}`);
  }

  // 1. menuIn animates opacity + transform, and reduced-motion short-circuits cleanly.
  {
    const f = createMotionDom({ reducedMotion: false });
    try {
      const menu = f.document.createElement("div");
      f.document.body.appendChild(menu);
      const p = f.window.morrowMotion.menuIn(menu, "top");
      assert.ok(menu.dataset.motion, "menuIn assigns motion token");
      const hasOpacity = f.animationCalls.some(c =>
        c.target === menu && JSON.stringify(c.keyframes).includes("opacity"),
      );
      assert.equal(hasOpacity, true, "menuIn must animate opacity alongside transform");
      await p;
      assert.equal(menu.dataset.motion, undefined, "menuIn clears token after finish");

      f.setReducedMotion(true);
      const callsBefore = f.animationCalls.length;
      await f.window.morrowMotion.menuIn(menu, "bottom");
      assert.equal(f.animationCalls.length, callsBefore, "reducedMotion menuIn starts 0 animations");
    } finally {
      f.close();
    }
  }

  // 2. swapContent rapid calls cancel previous animation immediately & reduced-motion/hidden short-circuits.
  {
    const f = createMotionDom({ reducedMotion: false });
    try {
      const box = f.document.createElement("div");
      f.document.body.appendChild(box);
      const p1 = f.window.morrowMotion.swapContent(box);
      const firstToken = box.dataset.motion;
      const firstAnims = box.getAnimations();
      assert.ok(firstToken && firstAnims.length > 0);
      const p2 = f.window.morrowMotion.swapContent(box);
      const secondToken = box.dataset.motion;
      assert.notEqual(secondToken, firstToken, "rapid swapContent assigns fresh token");
      assert.equal(firstAnims.every(a => a.cancelled), true, "rapid swapContent cancels prior WAAPI animation immediately");
      await Promise.all([p1, p2]);
      assert.equal(box.dataset.motion, undefined);
      assert.equal(box.style.opacity, "");
      assert.equal(box.style.transform, "");

      f.setReducedMotion(true);
      const countBefore = f.animationCalls.length;
      box.style.opacity = "0.5";
      await f.window.morrowMotion.swapContent(box);
      assert.equal(f.animationCalls.length, countBefore, "reducedMotion swapContent must not animate");
      assert.equal(box.style.opacity, "", "reducedMotion swapContent clears stale inline styles");
    } finally {
      f.close();
    }
  }

  // 3. openModal / closeModal race guards: double close dedup, open-during-close cancellation, external close, reducedMotion immediate close.
  {
    const f = createMotionDom({ reducedMotion: false });
    try {
      const m = f.window.morrowMotion;
      const dlg = f.document.createElement("dialog");
      f.document.body.appendChild(dlg);

      // Open -> close (dedup) -> reopen mid-close
      m.openModal(dlg);
      assert.equal(dlg.open, true);
      const c1 = m.closeModal(dlg);
      assert.equal(dlg.dataset.closing, "1");
      const c2 = m.closeModal(dlg);
      assert.equal(c1, c2, "duplicate closeModal returns same in-flight promise");

      m.openModal(dlg);
      assert.equal(dlg.open, true, "reopening during close keeps dialog open");
      assert.equal(dlg.dataset.closing, undefined, "reopening clears closing flag");
      await c1;
      assert.equal(dlg.open, true, "cancelled closeModal promise must not close reopened dialog");

      // Normal animated close completes
      await m.closeModal(dlg);
      assert.equal(dlg.open, false);
      assert.equal(dlg.dataset.closing, undefined);

      // External dialog.close() while closing cancels closing state immediately
      m.openModal(dlg);
      const cExt = m.closeModal(dlg);
      assert.equal(dlg.dataset.closing, "1");
      dlg.close();
      assert.equal(dlg.open, false);
      assert.equal(dlg.dataset.closing, undefined);
      await cExt;

      // Reduced motion closes synchronously
      f.setReducedMotion(true);
      m.openModal(dlg);
      assert.equal(dlg.open, true);
      const cRed = m.closeModal(dlg);
      assert.equal(dlg.open, false, "reducedMotion closeModal closes synchronously");
      assert.equal(dlg.dataset.closing, undefined);
      await cRed;

      // App-level data-reduced-motion="1" attribute mutation cancels active animations & clears tokens
      f.setReducedMotion(false);
      const attrBox = f.document.createElement("div");
      const attrBtn = f.document.createElement("button");
      attrBtn.className = "is-btn-activated";
      f.document.body.append(attrBox, attrBtn);
      const pAttr = m.swapContent(attrBox, { duration: 1 });
      const activeAnims = attrBox.getAnimations();
      assert.ok(attrBox.dataset.motion && activeAnims.length > 0, "swapContent starts active animation before attribute toggle");
      f.document.documentElement.dataset.reducedMotion = "1";
      await tick(0);
      assert.equal(attrBox.dataset.motion, undefined, "data-reduced-motion=1 clears [data-motion]");
      assert.equal(activeAnims.every(a => a.cancelled), true, "data-reduced-motion=1 cancels in-flight WAAPI animations");
      assert.equal(attrBtn.classList.contains("is-btn-activated"), false, "data-reduced-motion=1 clears .is-btn-activated");
      await pAttr;
      delete f.document.documentElement.dataset.reducedMotion;
    } finally {
      f.close();
    }
  }
}

async function testSubmodulesAndSpinnersJsdom() {
  const html = fs.readFileSync(path.join(rendererRoot, "index.html"), "utf8");
  const dom = new JSDOM(html, { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true });
  try {
    const { window } = dom;
    const { document } = window;
    window.matchMedia = query => ({
      matches: false,
      media: query,
      addEventListener() {},
      removeEventListener() {},
      addListener() {},
      removeListener() {},
    });
    window.requestAnimationFrame = fn => setTimeout(fn, 0);
    window.cancelAnimationFrame = id => clearTimeout(id);
    window.Element.prototype.animate = function (_k, _o) {
      return { finished: Promise.resolve(), cancel() {} };
    };
    window.Element.prototype.getAnimations = () => [];
    window.HTMLDialogElement.prototype.showModal = function () { this.setAttribute("open", ""); };
    window.HTMLDialogElement.prototype.close = function () {
      this.removeAttribute("open");
      this.dispatchEvent(new window.Event("close"));
    };
    for (const d of document.querySelectorAll("dialog")) {
      d.showModal = window.HTMLDialogElement.prototype.showModal;
      d.close = window.HTMLDialogElement.prototype.close;
    }

    const ctx = dom.getInternalVMContext();
    for (const file of [
      "motion.bundle.js",
      "../shared/compose-policy.js",
      "../shared/recipient-suggest.js",
      "../shared/translate-lang.js",
      "mail-html-sanitizer.js",
      "compose-format.js",
      "compose-draft-tools.js",
      "compose-recipient-paste.js",
      "compose-selection-format.js",
      "compose-table-paste.js",
      "compose-translation.js",
      "reader-attachment-save-list.js",
      "reader-links.js",
      "sent-followup.js",
      "spam-block.js",
      "timeline.js",
      "mail-templates.js",
    ]) {
      vm.runInContext(fs.readFileSync(path.resolve(rendererRoot, file), "utf8"), ctx);
    }

    // Check mail-templates #templates-list initial centre-centre loader + zero <button> pollution
    let resolveTemplates;
    ctx.$ = id => document.getElementById(id);
    ctx.selectedAccount = () => ({ id: "acc-1", email: "user@example.test", isLocal: false });
    ctx.state = { allInbox: false, outbox: false, view: "templates" };
    ctx.call = ch => {
      if (ch === "mail:listTemplates") return new Promise(res => { resolveTemplates = res; });
      return Promise.resolve({});
    };
    const pTemplates = window.morrowMailTemplates.refresh(true);
    const pendingLi = document.querySelector("#templates-list > li.body-pending");
    assert.ok(pendingLi, "#templates-list renders .body-pending spinner while loading");
    assert.ok(pendingLi.querySelector(".page-busy-spin"), "#templates-list loader has .page-busy-spin");
    assert.equal(document.querySelectorAll("#templates-list button").length, 0, "loader never injects <button> into #templates-list");
    resolveTemplates([{ id: "tpl-1", name: "Welcome", subject: "Hi", htmlBody: "<p>Hello</p>" }]);
    await pTemplates;
    assert.equal(document.querySelector("#templates-list > li.body-pending"), null);
    assert.equal(document.querySelectorAll("#templates-list button").length, 1);

    // Check spam-block #blocked-senders-list centre-centre loader
    let resolveRules;
    window.morrowSpamBlock.wire({
      state: { accounts: [{ id: "acc-1", email: "user@example.test", platform: "imap", folders: { primary: [], more: [] } }] },
      call: () => new Promise(res => { resolveRules = res; }),
      showStatus() {},
    });
    const pBlocked = window.morrowSpamBlock.loadBlockedSenders();
    const blockedLoader = document.querySelector("#blocked-senders-list > .body-pending");
    assert.ok(blockedLoader && blockedLoader.querySelector(".page-busy-spin"), "#blocked-senders-list shows .body-pending spinner while loading");
    assert.match(blockedLoader.textContent, /Loading blocked senders/);
    resolveRules({ api: true, backend: "imap", rules: [] });
    await pBlocked;
    assert.equal(document.querySelector("#blocked-senders-list > .body-pending"), null);

    // Check timeline #timeline-candidates + #timeline-busy centre-centre loaders
    let resolveSearch;
    let resolveGenerate;
    const tl = window.morrowTimeline.mount({
      api: {
        on() {},
        invoke: ch => {
          if (ch === "timeline:prepare") {
            return Promise.resolve({
              success: true,
              data: {
                manifestToken: "tok-1",
                optionsDigest: "dig-1",
                allowed: true,
                accounts: ["user@example.test"],
                threads: 1,
                coverage: { selected_message_count: 1, included_message_count: 1, omitted_message_count: 0 },
                limits: { calls: 1, outputTokens: 100, jobMs: 60000, inputBytes: 1000, sourceBytes: 1000 },
              },
            });
          }
          if (ch === "timeline:check" || ch === "timeline:list") return Promise.resolve({ success: true, data: ch === "timeline:list" ? [] : {} });
          if (ch === "timeline:search") return new Promise(res => { resolveSearch = res; });
          if (ch === "timeline:generate") return new Promise(res => { resolveGenerate = res; });
          return Promise.resolve({ success: true, data: {} });
        },
      },
    });
    await tl.open({ id: "m1", accountId: "acc-1", subject: "Subject" });
    assert.equal(document.getElementById("timeline-dialog").open, true);
    document.getElementById("timeline-mode").value = "case";
    document.getElementById("timeline-mode").dispatchEvent(new window.Event("change"));
    await tick(10);
    document.getElementById("timeline-search").value = "invoice";
    document.getElementById("timeline-search-button").click();
    assert.ok(document.querySelector("#timeline-candidates > .body-pending .page-busy-spin"), "#timeline-candidates shows centre-centre spinner while searching");
    resolveSearch({ success: true, data: { messages: [], matched: 0 } });
    await tick(10);
    assert.equal(document.querySelector("#timeline-candidates > .body-pending"), null);

    document.getElementById("timeline-mode").value = "thread";
    document.getElementById("timeline-mode").dispatchEvent(new window.Event("change"));
    await tick(10);
    document.getElementById("timeline-form").dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));
    await tick(5);
    assert.equal(document.getElementById("timeline-busy").hidden, false, "#timeline-busy spinner shown while generating");
    assert.equal(document.getElementById("timeline-status").textContent, "Preparing downloaded messages…");
    resolveGenerate({ success: true, data: { jobId: "job-1" } });
    await tick(5);
    document.getElementById("timeline-close").click();
    assert.equal(document.getElementById("timeline-dialog").dataset.closing, "1", "timeline close enters animated closing state");
    await tick(260);
    assert.equal(document.getElementById("timeline-dialog").open, false);

    // Check reader-find.css & ai-setup.html contracts
    const findCss = fs.readFileSync(path.join(rendererRoot, "reader-find.css"), "utf8");
    assert.match(findCss, /@keyframes\s+reader-find-in/);
    assert.match(findCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)/);
    const aiSetup = fs.readFileSync(path.join(rendererRoot, "ai-setup.html"), "utf8");
    assert.match(aiSetup, /transition:/);
    assert.match(aiSetup, /@media\s*\(prefers-reduced-motion:\s*reduce\)/);
  } finally {
    dom.window.close();
  }
}

async function testReceiptPdfThemeReducedMotionAndFocusJsdom() {
  const receiptCss = fs.readFileSync(path.join(rendererRoot, "receipt-pdf-preview.css"), "utf8");
  assert.match(receiptCss, /:root\[data-theme="light"\]\s*\{[^}]*color-scheme:\s*light;/s, "receipt-pdf-preview.css must override light color-scheme");
  assert.match(receiptCss, /:root\[data-theme="dark"\]\s*\{[^}]*color-scheme:\s*dark;/s, "receipt-pdf-preview.css must override dark color-scheme");
  assert.match(receiptCss, /:root\[data-reduced-motion="1"\]/, "receipt-pdf-preview.css must guard data-reduced-motion=1");

  const receiptHtml = fs.readFileSync(path.join(rendererRoot, "receipt-pdf-preview.html"), "utf8");
  const receiptJs = fs.readFileSync(path.join(rendererRoot, "receipt-pdf-preview.js"), "utf8");

  // 1. Storage read + live storage sync + pagehide cleanup + focus #retry on failure (when focus is on BODY)
  {
    const dom = new JSDOM(receiptHtml, { url: "https://morrow.localhost/renderer/receipt-pdf-preview.html", runScripts: "outside-only" });
    try {
      const { window } = dom;
      const { document } = window;
      window.localStorage.setItem("morrow.lookSync", JSON.stringify({ theme: "dark", accent: "#193C34", t: 1000 }));
      window.localStorage.setItem("morrow.reducedMotion", "1");
      let attempt = 0;
      window.receiptPdf = {
        bytes: async () => {
          attempt += 1;
          if (attempt === 1) throw new Error("transient preview error");
          return new Uint8Array([37, 80, 68, 70]);
        },
        ready: async () => true,
        save: async () => ({ ok: true }),
        cancel: async () => {},
      };
      window.morrowPdf = {
        render: async ({ onFirstPage }) => { onFirstPage(); },
      };
      vm.runInContext(receiptJs, dom.getInternalVMContext(), { filename: "receipt-pdf-preview.js" });
      await tick(10);

      assert.equal(document.documentElement.dataset.theme, "dark", "initial boot must sync dark theme from morrow.lookSync");
      assert.equal(document.documentElement.dataset.reducedMotion, "1", "initial boot must sync data-reduced-motion=1");
      const retry = document.getElementById("retry");
      assert.ok(retry && !retry.hidden, "preview failure must reveal #retry");
      assert.equal(document.activeElement, retry, "preview failure must move focus from BODY to #retry");

      // Live storage updates: theme dark -> light, reducedMotion "1" -> "0", then morrow.lookSync reducedMotion: true
      const lightPayload = JSON.stringify({ theme: "light", accent: "#193C34", t: 2000 });
      window.localStorage.setItem("morrow.lookSync", lightPayload);
      window.dispatchEvent(new window.StorageEvent("storage", { key: "morrow.lookSync", newValue: lightPayload }));
      assert.equal(document.documentElement.dataset.theme, "light", "storage event must hot-switch theme to light");

      window.localStorage.setItem("morrow.reducedMotion", "0");
      window.dispatchEvent(new window.StorageEvent("storage", { key: "morrow.reducedMotion", newValue: "0" }));
      assert.equal(document.documentElement.dataset.reducedMotion, undefined, "storage event=0 must clear data-reduced-motion");

      window.localStorage.removeItem("morrow.reducedMotion");
      const lookRmPayload = JSON.stringify({ theme: "dark", reducedMotion: true, t: 3000 });
      window.localStorage.setItem("morrow.lookSync", lookRmPayload);
      window.dispatchEvent(new window.StorageEvent("storage", { key: "morrow.lookSync", newValue: lookRmPayload }));
      assert.equal(document.documentElement.dataset.theme, "dark");
      assert.equal(document.documentElement.dataset.reducedMotion, "1", "morrow.lookSync reducedMotion=true must enable data-reduced-motion=1");

      // pagehide aborts listeners so later storage events are ignored cleanly
      window.dispatchEvent(new window.Event("pagehide"));
      const postHide = JSON.stringify({ theme: "light", reducedMotion: false, t: 4000 });
      window.dispatchEvent(new window.StorageEvent("storage", { key: "morrow.lookSync", newValue: postHide }));
      assert.equal(document.documentElement.dataset.theme, "dark", "pagehide must detach storage listener");
    } finally {
      dom.window.close();
    }
  }

  // 2. SecurityError resilience when localStorage throws + focus preserved on #cancel during failure
  {
    const dom = new JSDOM(receiptHtml, { url: "https://morrow.localhost/renderer/receipt-pdf-preview.html", runScripts: "outside-only" });
    try {
      const { window } = dom;
      const { document } = window;
      Object.defineProperty(window, "localStorage", {
        configurable: true,
        get() { throw new Error("SecurityError: storage blocked"); },
      });
      let failBytes;
      window.receiptPdf = {
        bytes: () => new Promise((_, rej) => { failBytes = () => rej(new Error("boom")); }),
        ready: async () => true,
        save: async () => ({ ok: true }),
        cancel: async () => {},
      };
      window.morrowPdf = { render: async () => {} };
      vm.runInContext(receiptJs, dom.getInternalVMContext(), { filename: "receipt-pdf-preview.js" });
      const cancelBtn = document.getElementById("cancel");
      cancelBtn.focus();
      assert.equal(document.activeElement, cancelBtn);
      failBytes();
      await tick(10);
      assert.equal(document.getElementById("retry").hidden, false);
      assert.equal(document.activeElement, cancelBtn, "preview failure must not steal focus already on #cancel");
    } finally {
      dom.window.close();
    }
  }
}

async function testRealChromiumSubmodulesAndPreview() {
  const pw = resolvePlaywright();
  if (!pw) {
    console.log("motion-submodules-and-preview-browser-skipped (playwright not installed)");
    return;
  }
  const executablePath = resolveChromiumExecutable({ playwrightModule: pw });
  const server = http.createServer((req, res) => {
    const pathname = new URL(req.url, "http://127.0.0.1").pathname;
    if (pathname === "/favicon.ico") return res.writeHead(204).end();
    const rel = pathname.replace(/^\/+/, "");
    const target = path.resolve(root, rel);
    if (!target.startsWith(root + path.sep) || !fs.existsSync(target)) return res.writeHead(404).end();
    let body = fs.readFileSync(target);
    if (target === path.join(rendererRoot, "app.js")) {
      body = body.toString("utf8").replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
    }
    const ext = path.extname(target);
    const type = ext === ".js" ? "text/javascript; charset=utf-8"
      : ext === ".css" ? "text/css; charset=utf-8"
      : ext === ".html" ? "text/html; charset=utf-8"
      : ext === ".svg" ? "image/svg+xml"
      : "application/octet-stream";
    res.setHeader("Content-Type", type);
    res.end(body);
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}`;
  const browser = await pw.chromium.launch({
    ...(executablePath ? { executablePath } : {}),
    headless: true,
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });

  const errors = [];
  const external = [];
  try {
    // Part A: Main window with reducedMotion: "no-preference" testing all 10 submodule dialogs + centre-centre spinners
    const ctxNormal = await browser.newContext({ viewport: { width: 1280, height: 900 }, reducedMotion: "no-preference" });
    const page = await ctxNormal.newPage();
    page.setDefaultTimeout(8000);
    page.on("pageerror", err => errors.push(`normal pageerror: ${err.message}`));
    page.on("console", msg => {
      if (msg.type() === "error") errors.push(`normal console.error: ${msg.text()}`);
    });
    await page.route("**/*", route => {
      const url = new URL(route.request().url());
      if (url.origin === baseUrl) return route.continue();
      external.push(url.href);
      return route.abort();
    });
    await page.addInitScript(() => {
      window.morrow = { on() { return () => {}; }, invoke: async () => ({ success: true, data: null }) };
    });

    await page.goto(`${baseUrl}/renderer/index.html`);
    await page.waitForFunction(() => typeof wire === "function" && typeof window.morrowMotion === "object");

    // Seed synthetic shell state and test openModal/closeModal + swapContent + menuIn + 10 submodules
    const shellMetrics = await page.evaluate(async () => {
      wire();
      state.accounts = [{
        id: "acc-1",
        email: "owner@fixture.invalid",
        name: "Owner",
        platform: "imap",
        folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] },
      }];
      state.accountId = "acc-1";
      state.folderId = "INBOX";
      state.composeMeta = { accountId: "acc-1", kind: "new", fromAddress: "owner@fixture.invalid" };
      state.composeSession = 1;
      state.composeInitializing = false;
      state.composePending = false;
      state.composeQueued = false;
      state.composeIdentityError = null;
      state.composeFileJobs = [];
      state.composeAttachments = [];
      state.composeQuote = null;
      state.signatureText = "";
      state.signatureHtml = "";

      // 1. compose-selection-format (#compose-link) animated submit inserts link into #compose-editor AFTER closeModal finishes
      openDialog("compose");
      const editor = document.getElementById("compose-editor");
      editor.innerHTML = "<p>hello link world</p>";
      const pText = editor.querySelector("p").firstChild;
      const r1 = document.createRange();
      r1.setStart(pText, 6);
      r1.setEnd(pText, 10);
      const sel = document.getSelection();
      sel.removeAllRanges();
      sel.addRange(r1);
      editor.focus();
      document.getElementById("compose-link-open").click();
      const linkDialog = document.getElementById("compose-link");
      const linkOpened = linkDialog.open;
      document.getElementById("compose-link-address").value = "https://example.com/path";
      document.getElementById("compose-link-form").requestSubmit();
      await new Promise(r => setTimeout(r, 220));
      const linkInserted = !!editor.querySelector('a[href="https://example.com/path"]');
      const linkClosed = !linkDialog.open;

      // 2. compose-table-paste (#compose-paste-table) animated submit inserts table AFTER closeModal finishes
      const pAfter = editor.querySelector("p");
      const r2 = document.createRange();
      r2.selectNodeContents(pAfter);
      r2.collapse(false);
      sel.removeAllRanges();
      sel.addRange(r2);
      editor.focus();
      document.getElementById("compose-paste-table-open").click();
      const tableDialog = document.getElementById("compose-paste-table");
      const tableOpened = tableDialog.open;
      const tableText = document.getElementById("compose-paste-table-text");
      tableText.value = "ColA\tColB\n1\t2";
      tableText.dispatchEvent(new Event("input", { bubbles: true }));
      document.getElementById("compose-paste-table-form").requestSubmit();
      await new Promise(r => setTimeout(r, 220));
      const tableInserted = !!editor.querySelector("table");
      const tableClosed = !tableDialog.open;

      // 3. compose-draft-tools (.compose-draft-comparison) open, Escape close, focus restore
      let draftFocusRestored = false;
      window.morrowComposeDraftTools.compare(
        { subject: "A", textBody: "Local" },
        { subject: "B", textBody: "Saved" },
        () => { draftFocusRestored = true; },
      );
      const cmp = document.querySelector("dialog.compose-draft-comparison");
      const cmpOpened = !!(cmp && cmp.open);
      cmp.dispatchEvent(new Event("cancel", { cancelable: true }));
      await new Promise(r => setTimeout(r, 220));
      const cmpClosed = !document.querySelector("dialog.compose-draft-comparison");

      // 4. compose-translation (#compose-translation) animated open, translate, & replace AFTER closeModal finishes
      const trStatus = await (async () => {
        const prevApiInvoke = api.invoke;
        api.invoke = async (ch, params) => {
          if (ch === "compose:translateSelection") {
            if (params.action === "prepare") {
              return { ok: true, token: "tok-tr", label: "Test", destination: "Local", model: "m" };
            }
            if (params.action === "translate") {
              return { ok: true, text: "Hello" };
            }
            if (params.action === "validate") {
              return { ok: true };
            }
          }
          return prevApiInvoke(ch, params);
        };
        editor.innerHTML = "<p>Bonjour world</p>";
        const tNode = editor.querySelector("p").firstChild;
        const trRange = document.createRange();
        trRange.setStart(tNode, 0);
        trRange.setEnd(tNode, 7);
        sel.removeAllRanges();
        sel.addRange(trRange);
        editor.focus();
        document.getElementById("compose-translate-selection").click();
        const trDlg = document.getElementById("compose-translation");
        const opened = trDlg.open;
        await new Promise(r => setTimeout(r, 20));
        document.getElementById("compose-translation-send").click();
        await new Promise(r => setTimeout(r, 20));
        document.getElementById("compose-translation-replace").click();
        await new Promise(r => setTimeout(r, 220));
        api.invoke = prevApiInvoke;
        return {
          opened,
          closed: !trDlg.open,
          replaced: editor.textContent.includes("Hello world"),
        };
      })();

      // 4b. compose-recipient-paste (#compose-recipient-paste) animated open, submit & focus restore
      const rpDlg = document.getElementById("compose-recipient-paste");
      const toEntry = document.getElementById("compose-to-entry");
      toEntry.focus();
      const dt = new DataTransfer();
      dt.setData("text/plain", "bad-row\nalice@example.com");
      toEntry.dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
      const rpOpened = rpDlg.open;
      document.getElementById("compose-recipient-paste-form").requestSubmit();
      await new Promise(r => setTimeout(r, 220));
      const rpClosed = !rpDlg.open;
      const rpFocusRestored = document.activeElement === toEntry;
      const rpApplied = document.getElementById("compose-to").value.includes("alice@example.com");

      state.composeInputVersions = state.composeInputVersions || { to: 0, cc: 0, bcc: 0, subject: 0, body: 0 };
      state.composeBaseline = composeSnapshot();
      closeDialog("compose");
      await new Promise(r => setTimeout(r, 220));

      // 5. Blocked senders centre-centre spinner geometry
      showPrimary("brain", "brain");
      showBrainPane("blocked");
      let resolveBlocked;
      window.morrowSpamBlock.wire({
        state: { accounts: state.accounts },
        call: () => new Promise(res => { resolveBlocked = res; }),
        openDialog,
        closeDialog,
        showStatus() {},
      });
      const blockedPromise = window.morrowSpamBlock.loadBlockedSenders();
      await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
      const blockedList = document.getElementById("blocked-senders-list");
      const blockedSpin = blockedList.querySelector(".page-busy-spin");
      const blockedLabel = blockedList.querySelector(".body-pending-label");
      const bListRect = blockedList.getBoundingClientRect();
      const bSpinRect = blockedSpin.getBoundingClientRect();
      const bLabelRect = blockedLabel.getBoundingClientRect();
      const bGroupTop = Math.min(bSpinRect.top, bLabelRect.top);
      const bGroupBottom = Math.max(bSpinRect.bottom, bLabelRect.bottom);
      const bSpinAnim = getComputedStyle(blockedSpin).animationName;
      resolveBlocked({ api: true, backend: "imap", rules: [] });
      await blockedPromise;

      // 6. Templates list centre-centre spinner geometry
      showPrimary("templates", "templates-panel");
      let resolveTpl;
      call = ch => ch === "mail:listTemplates" ? new Promise(res => { resolveTpl = res; }) : Promise.resolve({});
      const tplPromise = window.morrowMailTemplates.refresh(true);
      await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
      const tplList = document.getElementById("templates-list");
      const tplSpin = tplList.querySelector(".page-busy-spin");
      const tplLabel = tplList.querySelector(".body-pending-label");
      const tListRect = tplList.getBoundingClientRect();
      const tSpinRect = tplSpin.getBoundingClientRect();
      const tLabelRect = tplLabel.getBoundingClientRect();
      const tGroupTop = Math.min(tSpinRect.top, tLabelRect.top);
      const tGroupBottom = Math.max(tSpinRect.bottom, tLabelRect.bottom);
      resolveTpl([{ id: "t1", name: "Intro", subject: "Hello", htmlBody: "<p>Hi</p>" }]);
      await tplPromise;

      // 7. reader-links + reader-find + sent-followup + reader-attachment-save-list
      showPrimary("mail", "shell");
      const readerBox = document.createElement("div");
      readerBox.innerHTML = '<p><a href="https://example.com/item" target="_blank">Item</a></p>';
      const readerControls = document.createElement("div");
      document.getElementById("reader").append(readerControls, readerBox);
      window.morrowReaderLinks.mount(readerBox, () => true, readerControls);
      readerControls.querySelector(".reader-links-trigger").click();
      const rlDlg = document.getElementById("reader-links-dialog");
      const rlOpened = !!(rlDlg && rlDlg.open);
      rlDlg.querySelector("header button").click();
      await new Promise(r => setTimeout(r, 220));
      const rlClosed = !document.getElementById("reader-links-dialog");
      window.morrowReaderLinks.clear();

      // sent-followup open + Escape close
      const sf = window.morrowSentFollowups.create({ call: async () => [], paintOriginal() {} });
      const sfHost = document.createElement("div");
      document.body.append(sfHost);
      sf.installList(sfHost);
      sfHost.querySelector("button").click();
      const sfDlg = document.getElementById("sent-followups-dialog");
      const sfOpened = !!(sfDlg && sfDlg.open);
      sfDlg.dispatchEvent(new Event("cancel", { cancelable: true }));
      await new Promise(r => setTimeout(r, 220));
      const sfClosed = !sfDlg.open;
      sfHost.remove();

      // reader-attachment-save-list open + dismiss
      const saveBtn = document.getElementById("reader-save-list-open");
      saveBtn.hidden = false;
      saveBtn.click();
      const slDlg = document.getElementById("reader-save-list");
      const slOpened = slDlg.open;
      document.getElementById("reader-save-list-back").click();
      await new Promise(r => setTimeout(r, 220));
      const slClosed = !slDlg.open;

      // 8. timeline (#timeline-dialog) & spam-block (#spam-block-dialog) animated open & close
      const prevTlInvoke = api.invoke;
      api.invoke = async ch => {
        if (ch === "timeline:prepare") {
          return {
            success: true,
            data: {
              manifestToken: "tl-tok",
              optionsDigest: "tl-dig",
              allowed: true,
              accounts: ["owner@fixture.invalid"],
              threads: 1,
              coverage: { selected_message_count: 1, included_message_count: 1, omitted_message_count: 0 },
              limits: { calls: 1, outputTokens: 100, jobMs: 60000, inputBytes: 1000, sourceBytes: 1000 },
            },
          };
        }
        if (ch === "timeline:check" || ch === "timeline:list") return { success: true, data: ch === "timeline:list" ? [] : {} };
        return prevTlInvoke(ch);
      };
      const tlView = window.morrowTimeline.mount({ api });
      await tlView.open({ id: "m-tl", accountId: "acc-1", subject: "Timeline test" });
      const tlDlg = document.getElementById("timeline-dialog");
      const tlOpened = tlDlg.open;
      document.getElementById("timeline-close").click();
      await new Promise(r => setTimeout(r, 220));
      const tlClosed = !tlDlg.open;
      api.invoke = prevTlInvoke;

      window.morrowSpamBlock.wire({ state: { accounts: state.accounts }, call: async () => ({}), showStatus() {} });
      window.morrowSpamBlock.openBlockSenderDialog(state.accounts[0], "spam@cold.example");
      const sbDlg = document.getElementById("spam-block-dialog");
      const sbOpened = sbDlg.open;
      document.getElementById("spam-block-cancel").click();
      await new Promise(r => setTimeout(r, 220));
      const sbClosed = !sbDlg.open;

      return {
        linkOpened, linkInserted, linkClosed,
        tableOpened, tableInserted, tableClosed,
        cmpOpened, cmpClosed, draftFocusRestored,
        trStatus,
        rpOpened, rpClosed, rpFocusRestored, rpApplied,
        rlOpened, rlClosed,
        sfOpened, sfClosed,
        slOpened, slClosed,
        tlOpened, tlClosed,
        sbOpened, sbClosed,
        bSpinAnim,
        blockedCenterDeltaX: Math.abs((bSpinRect.left + bSpinRect.width / 2) - (bListRect.left + bListRect.width / 2)),
        blockedCenterDeltaY: Math.abs((bSpinRect.top + bSpinRect.height / 2) - (bListRect.top + bListRect.height / 2)),
        blockedGroupDeltaY: Math.abs(((bGroupTop + bGroupBottom) / 2) - (bListRect.top + bListRect.height / 2)),
        tplCenterDeltaX: Math.abs((tSpinRect.left + tSpinRect.width / 2) - (tListRect.left + tListRect.width / 2)),
        tplCenterDeltaY: Math.abs((tSpinRect.top + tSpinRect.height / 2) - (tListRect.top + tListRect.height / 2)),
        tplGroupDeltaY: Math.abs(((tGroupTop + tGroupBottom) / 2) - (tListRect.top + tListRect.height / 2)),
      };
    });

    assert.equal(shellMetrics.linkOpened && shellMetrics.linkInserted && shellMetrics.linkClosed, true);
    assert.equal(shellMetrics.tableOpened && shellMetrics.tableInserted && shellMetrics.tableClosed, true);
    assert.equal(shellMetrics.cmpOpened && shellMetrics.cmpClosed && shellMetrics.draftFocusRestored, true);
    assert.equal(shellMetrics.trStatus.opened && shellMetrics.trStatus.closed && shellMetrics.trStatus.replaced, true);
    assert.equal(shellMetrics.rpOpened && shellMetrics.rpClosed && shellMetrics.rpFocusRestored && shellMetrics.rpApplied, true);
    assert.equal(shellMetrics.rlOpened && shellMetrics.rlClosed, true);
    assert.equal(shellMetrics.sfOpened && shellMetrics.sfClosed, true);
    assert.equal(shellMetrics.slOpened && shellMetrics.slClosed, true);
    assert.equal(shellMetrics.tlOpened && shellMetrics.tlClosed, true);
    assert.equal(shellMetrics.sbOpened && shellMetrics.sbClosed, true);
    assert.notEqual(shellMetrics.bSpinAnim, "none");
    assert.ok(shellMetrics.blockedCenterDeltaX <= 4, `blocked spinner X delta ${shellMetrics.blockedCenterDeltaX}`);
    assert.ok(shellMetrics.blockedCenterDeltaY <= 16, `blocked spinner Y delta ${shellMetrics.blockedCenterDeltaY}`);
    assert.ok(shellMetrics.blockedGroupDeltaY <= 4, `blocked spinner+label group Y delta ${shellMetrics.blockedGroupDeltaY}`);
    assert.ok(shellMetrics.tplCenterDeltaX <= 4, `templates spinner X delta ${shellMetrics.tplCenterDeltaX}`);
    // app.css .body-pending keeps 28px/36px asymmetric padding until Slice 2 normalizes it to 32px 20px (4px group offset).
    assert.ok(shellMetrics.tplCenterDeltaY <= 20, `templates spinner Y delta ${shellMetrics.tplCenterDeltaY}`);
    assert.ok(shellMetrics.tplGroupDeltaY <= 5, `templates spinner+label group Y delta ${shellMetrics.tplGroupDeltaY}`);

    await ctxNormal.close();

    // Part B: receipt-pdf-preview.html #stage centre-centre spinner at 1280x900 & 800x600 + reducedMotion
    const pdfBytes = Array.from(syntheticPdfBytes(2, 595, 842, "Receipt Page"));
    for (const [viewport, reduced] of [
      [{ width: 1280, height: 900 }, "no-preference"],
      [{ width: 800, height: 600 }, "no-preference"],
      [{ width: 1280, height: 900 }, "reduce"],
    ]) {
      const ctxPdf = await browser.newContext({ viewport, reducedMotion: reduced });
      const pdfPage = await ctxPdf.newPage();
      pdfPage.setDefaultTimeout(8000);
      pdfPage.on("pageerror", err => errors.push(`pdf(${reduced}) pageerror: ${err.message}`));
      pdfPage.on("console", msg => { if (msg.type() === "error") errors.push(`pdf(${reduced}) console: ${msg.text()}`); });
      await pdfPage.route("**/*", route => {
        const url = new URL(route.request().url());
        if (url.origin === baseUrl) return route.continue();
        external.push(url.href);
        return route.abort();
      });
      await pdfPage.addInitScript(bytes => {
        window.__releasePdf = null;
        window.receiptPdf = {
          bytes: () => new Promise(res => { window.__releasePdf = () => res(new Uint8Array(bytes)); }),
          ready: async () => true,
          save: async () => ({}),
          cancel: async () => {},
        };
      }, pdfBytes);
      await pdfPage.goto(`${baseUrl}/renderer/receipt-pdf-preview.html`);
      await pdfPage.waitForSelector("#stage-busy .stage-busy-spin");
      const geom = await pdfPage.evaluate(() => {
        const stage = document.getElementById("stage").getBoundingClientRect();
        const busy = document.getElementById("stage-busy");
        const spin = busy.querySelector(".stage-busy-spin");
        const spinRect = spin.getBoundingClientRect();
        return {
          hidden: busy.hidden,
          spinAnim: getComputedStyle(spin).animationName,
          dx: Math.abs((spinRect.left + spinRect.width / 2) - (stage.left + stage.width / 2)),
          dy: Math.abs((spinRect.top + spinRect.height / 2) - (stage.top + stage.height / 2)),
        };
      });
      assert.equal(geom.hidden, false);
      assert.ok(geom.dx <= 4, `receipt spinner X delta (${viewport.width}x${viewport.height}): ${geom.dx}`);
      assert.ok(geom.dy <= 16, `receipt spinner Y delta (${viewport.width}x${viewport.height}): ${geom.dy}`);
      if (reduced === "reduce") assert.equal(geom.spinAnim, "none");
      else {
        assert.notEqual(geom.spinAnim, "none");
        const attrSpinAnim = await pdfPage.evaluate(() => {
          document.documentElement.dataset.reducedMotion = "1";
          const res = getComputedStyle(document.querySelector(".stage-busy-spin")).animationName;
          delete document.documentElement.dataset.reducedMotion;
          return res;
        });
        assert.equal(attrSpinAnim, "none", "receipt-pdf-preview stage-busy-spin must stop under data-reduced-motion=1");
      }

      await pdfPage.evaluate(() => window.__releasePdf());
      await pdfPage.waitForFunction(() => document.getElementById("stage-busy").hidden === true && !document.getElementById("save").disabled);
      assert.equal(await pdfPage.locator("#pages").evaluate(el => el.classList.contains("is-revealed")), true);
      await ctxPdf.close();
    }


    // Part B2: receipt-pdf-preview.html persisted in-app theme + data-reduced-motion="1" + live storage sync + error focus #retry
    {
      const ctxSync = await browser.newContext({
        viewport: { width: 1024, height: 768 },
        colorScheme: "light",
        reducedMotion: "no-preference",
      });
      const syncPage = await ctxSync.newPage();
      syncPage.setDefaultTimeout(8000);
      syncPage.on("pageerror", err => errors.push(`pdf(sync) pageerror: ${err.message}`));
      syncPage.on("console", msg => { if (msg.type() === "error") errors.push(`pdf(sync) console: ${msg.text()}`); });
      await syncPage.route("**/*", route => {
        const url = new URL(route.request().url());
        if (url.origin === baseUrl) return route.continue();
        external.push(url.href);
        return route.abort();
      });
      await syncPage.addInitScript(() => {
        localStorage.setItem("morrow.lookSync", JSON.stringify({ theme: "dark", accent: "#193C34", t: 1000 }));
        localStorage.setItem("morrow.reducedMotion", "1");
        window.__failPdf = null;
        window.receiptPdf = {
          bytes: () => new Promise((_, rej) => { window.__failPdf = () => rej(new Error("synthetic preview failure")); }),
          ready: async () => true,
          save: async () => ({}),
          cancel: async () => {},
        };
      });
      await syncPage.goto(`${baseUrl}/renderer/receipt-pdf-preview.html`);
      await syncPage.waitForSelector("#stage-busy .stage-busy-spin");

      const darkRm = await syncPage.evaluate(() => {
        const root = document.documentElement;
        const rs = getComputedStyle(root);
        return {
          theme: root.dataset.theme,
          reducedMotion: root.dataset.reducedMotion,
          colorScheme: rs.colorScheme,
          bg: rs.backgroundColor,
          color: rs.color,
          spinAnim: getComputedStyle(document.querySelector(".stage-busy-spin")).animationName,
          btnTransition: getComputedStyle(document.getElementById("cancel")).transitionDuration,
        };
      });
      assert.equal(darkRm.theme, "dark", "receipt-pdf-preview must read dark theme from morrow.lookSync");
      assert.equal(darkRm.reducedMotion, "1", "receipt-pdf-preview must set data-reduced-motion=1 from storage");
      assert.equal(darkRm.colorScheme, "dark", "dark theme must force color-scheme: dark even under light OS");
      assert.equal(darkRm.bg, "rgb(20, 20, 20)", "dark theme must apply Morrow dark surface");
      assert.equal(darkRm.color, "rgb(255, 255, 255)", "dark theme must apply Morrow dark ink");
      assert.equal(darkRm.spinAnim, "none", "persisted data-reduced-motion=1 must stop .stage-busy-spin animation");
      assert.equal(darkRm.btnTransition, "0s", "persisted data-reduced-motion=1 must disable button transitions");

      // Live storage hot-sync: switch to light theme & disable reduced motion
      const lightLive = await syncPage.evaluate(() => {
        const payload = JSON.stringify({ theme: "light", accent: "#193C34", t: 2000 });
        localStorage.setItem("morrow.lookSync", payload);
        window.dispatchEvent(new StorageEvent("storage", { key: "morrow.lookSync", newValue: payload }));
        localStorage.setItem("morrow.reducedMotion", "0");
        window.dispatchEvent(new StorageEvent("storage", { key: "morrow.reducedMotion", newValue: "0" }));
        const root = document.documentElement;
        const rs = getComputedStyle(root);
        return {
          theme: root.dataset.theme,
          reducedMotion: root.dataset.reducedMotion ?? null,
          colorScheme: rs.colorScheme,
          bg: rs.backgroundColor,
          color: rs.color,
          spinAnim: getComputedStyle(document.querySelector(".stage-busy-spin")).animationName,
          btnTransition: getComputedStyle(document.getElementById("cancel")).transitionDuration,
        };
      });
      assert.equal(lightLive.theme, "light", "storage event must switch data-theme to light");
      assert.equal(lightLive.reducedMotion, null, "storage event=0 must clear data-reduced-motion");
      assert.equal(lightLive.colorScheme, "light", "light theme must force color-scheme: light");
      assert.equal(lightLive.bg, "rgb(255, 255, 255)", "light theme must apply Morrow light surface");
      assert.equal(lightLive.color, "rgb(16, 40, 34)", "light theme must apply Morrow light ink");
      assert.notEqual(lightLive.spinAnim, "none", "clearing reduced motion must resume spinner animation");
      assert.notEqual(lightLive.btnTransition, "0s", "clearing reduced motion must restore button transitions");

      // Preview failure must disable #save, show #retry, and move focus to #retry
      await syncPage.evaluate(() => window.__failPdf());
      await syncPage.waitForSelector("#retry:not([hidden])");
      const errFocus = await syncPage.evaluate(() => ({
        activeId: document.activeElement?.id || "",
        saveDisabled: document.getElementById("save").disabled,
        retryHidden: document.getElementById("retry").hidden,
      }));
      assert.equal(errFocus.saveDisabled, true, "#save must remain disabled on preview error");
      assert.equal(errFocus.retryHidden, false, "#retry must be visible on preview error");
      assert.equal(errFocus.activeId, "retry", "preview failure must move keyboard focus to #retry");
      await ctxSync.close();
    }

    // Part C: ai-setup.html OS x in-app theme sync, link contrast >= 4.5:1, and reduced-motion guard
    for (const reduced of ["no-preference", "reduce"]) {
      const ctxSetup = await browser.newContext({ viewport: { width: 800, height: 700 }, reducedMotion: reduced });
      const setupPage = await ctxSetup.newPage();
      setupPage.on("pageerror", err => errors.push(`ai-setup(${reduced}) pageerror: ${err.message}`));
      setupPage.on("console", msg => { if (msg.type() === "error") errors.push(`ai-setup(${reduced}) console: ${msg.text()}`); });
      await setupPage.route("**/*", route => {
        const url = new URL(route.request().url());
        if (url.origin === baseUrl) return route.continue();
        external.push(url.href);
        return route.abort();
      });
      await setupPage.addInitScript(() => {
        window.aiSetup = {
          get: async () => ({ authMode: "api_key", baseUrl: "", model: "", hasKey: false }),
          save: async c => c,
          listModels: async () => ({ ok: true, models: [] }),
          test: async () => ({ ok: true, preview: "ok" }),
          consentStatus: async () => ({ ready: false, manual: false, background: false }),
          consentGrant: async () => ({}),
          consentRevoke: async () => ({}),
          chatgptStatus: async () => ({ available: false, connected: false, accounts: [] }),
        };
      });
      await setupPage.goto(`${baseUrl}/renderer/ai-setup.html`);
      const saveBtnTransition = await setupPage.locator("#save").evaluate(el => getComputedStyle(el).transitionDuration);
      if (reduced === "reduce") assert.equal(saveBtnTransition, "0s");
      else assert.notEqual(saveBtnTransition, "0s");
      await ctxSetup.close();
    }

    for (const [osScheme, appTheme] of [
      ["light", "light"],
      ["light", "dark"],
      ["dark", "light"],
      ["dark", "dark"],
    ]) {
      const ctxAiSync = await browser.newContext({
        viewport: { width: 800, height: 700 },
        colorScheme: osScheme,
        reducedMotion: "no-preference",
      });
      const aiPage = await ctxAiSync.newPage();
      aiPage.on("pageerror", err => errors.push(`ai-setup(${osScheme}/${appTheme}) pageerror: ${err.message}`));
      aiPage.on("console", msg => { if (msg.type() === "error") errors.push(`ai-setup(${osScheme}/${appTheme}) console: ${msg.text()}`); });
      await aiPage.route("**/*", route => {
        const url = new URL(route.request().url());
        if (url.origin === baseUrl) return route.continue();
        external.push(url.href);
        return route.abort();
      });
      await aiPage.addInitScript(({ theme }) => {
        localStorage.setItem("morrow.lookSync", JSON.stringify({ theme, accent: "#193C34", t: 1000 }));
        localStorage.setItem("morrow.reducedMotion", "1");
        window.aiSetup = {
          get: async () => ({ authMode: "chatgpt", baseUrl: "", model: "", hasKey: false, chatgptModel: "gpt-5" }),
          save: async c => c,
          listModels: async () => ({ ok: true, models: [], choices: [] }),
          test: async () => ({ ok: true, preview: "ok" }),
          consentStatus: async () => ({ ready: true, manual: true, background: false, token: "t" }),
          consentGrant: async () => ({}),
          consentRevoke: async () => ({}),
          chatgptStatus: async () => ({ available: true, connected: true, activeId: "c1", planEnabled: true, accounts: [{ id: "c1", label: "a@b.test", connected: true }] }),
        };
      }, { theme: appTheme });
      await aiPage.goto(`${baseUrl}/renderer/ai-setup.html`);
      await aiPage.waitForSelector('a[href*="chatgpt.com"]');
      const metrics = await aiPage.evaluate(() => {
        const parseRgb = s => (s.match(/\d+(\.\d+)?/g) || [0, 0, 0]).slice(0, 3).map(Number);
        const lum = ([r, g, b]) => [r, g, b].map(v => {
          v /= 255;
          return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
        }).reduce((acc, v, i) => acc + v * [0.2126, 0.7152, 0.0722][i], 0);
        const contrast = (c1, c2) => {
          const l1 = lum(parseRgb(c1)), l2 = lum(parseRgb(c2));
          return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
        };
        const root = document.documentElement;
        const a = document.querySelector('a[href*="chatgpt.com"]');
        const bg = getComputedStyle(document.body).backgroundColor;
        const btnLeaks = [...document.querySelectorAll("button")].filter(b => {
          const st = getComputedStyle(b);
          return st.transitionDuration !== "0s" || st.transform !== "none";
        }).map(b => b.id);
        return {
          theme: root.dataset.theme,
          reducedMotion: root.dataset.reducedMotion,
          colorScheme: getComputedStyle(root).colorScheme,
          linkContrast: contrast(getComputedStyle(a).color, bg),
          btnLeaks,
        };
      });
      assert.equal(metrics.theme, appTheme, `ai-setup(${osScheme}/${appTheme}) must sync data-theme`);
      assert.equal(metrics.reducedMotion, "1", `ai-setup(${osScheme}/${appTheme}) must sync data-reduced-motion=1`);
      assert.equal(metrics.colorScheme, appTheme, `ai-setup(${osScheme}/${appTheme}) must force color-scheme=${appTheme}`);
      assert.ok(metrics.linkContrast >= 4.5, `ai-setup(${osScheme}/${appTheme}) link contrast must be >= 4.5:1 (got ${metrics.linkContrast.toFixed(2)})`);
      assert.deepEqual(metrics.btnLeaks, [], `ai-setup(${osScheme}/${appTheme}) reduced-motion button leaks: ${JSON.stringify(metrics.btnLeaks)}`);
      await ctxAiSync.close();
    }

    assert.deepEqual(errors, [], `Browser errors: ${JSON.stringify(errors)}`);
    assert.deepEqual(external, [], `External requests blocked: ${JSON.stringify(external)}`);
  } finally {
    await browser.close();
    await new Promise(resolve => server.close(resolve));
  }
}

async function run() {
  await testMotionPrimitivesJsdom();
  await testSubmodulesAndSpinnersJsdom();
  await testReceiptPdfThemeReducedMotionAndFocusJsdom();
  await testRealChromiumSubmodulesAndPreview();
  console.log("motion-submodules-and-preview-ok");
}

if (require.main === module) {
  run().catch(error => {
    console.error(error);
    process.exit(1);
  });
}

module.exports = { run };
