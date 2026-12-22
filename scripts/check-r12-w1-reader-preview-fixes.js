// Regression checks for R12 Wave 1b Reader / Preview / Sanitizer fixes (8 bugs):
// 1. [P1] reader-links.js: external dialog.close() (e.g. notification dismissal) clears dialog ref & removes DOM node so trigger reopens cleanly
// 2. [P1] receipt-pdf-preview.css: 3-row grid (auto auto minmax(0, 1fr)), #stage position: relative, .pdf-preview-controls styles (no collapse/overlap)
// 3. [P2] pdf-preview.js (+ bundle): jumping via go(N) keeps scrollTop and pageInput anchored to N while earlier pages insert/resize in background (until manual user scroll)
// 4. [P2/P3] reader-quote-fold.js: Thunderbird-style always-expanded blockquote.reader-quote-block[data-quote-depth] bars with prefix stripping, nested > stack, '-- ' signature & 4-space code exemption, and hidden quote skipping
// 5. [P2] mail-html-sanitizer.js: (a) remoteImages=false removes blocked url() layers cleanly at top-level commas without dangling commas; (b) mailStyleRules->mailScopeSelector forwards scopedNames without double .mmail-mmail- / #mmail-mmail-
// 6. [P2] reader-presentation.js: markDirectProse treats <img> and inline links/spans containing <img> as run breakpoints so images are not wrapped inside 68ch .reader-direct-prose
// 7. [P3] reader-navigation.js: history.remove(entry) resets cursor=-1 on empty list and converges safely when removing index===cursor without out-of-bounds or promoting Forward to Back
// 8. [P3] attachment-data-preview.js: render() clears previous table before rendering and guards status == null
//
// Run offline JSDOM checks: node scripts/check-r12-w1-reader-preview-fixes.js
// Run live Headless Chrome CDP checks: node scripts/check-r12-w1-reader-preview-fixes.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { resolveChromiumExecutable, launchCdpBrowser, waitForDevToolsUrl } = require("./lib/test-chromium");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { pathToFileURL } = require("node:url");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function contentTypeFor(filePath) {
  if (filePath.endsWith(".js") || filePath.endsWith(".mjs")) return "text/javascript; charset=utf-8";
  if (filePath.endsWith(".css")) return "text/css; charset=utf-8";
  if (filePath.endsWith(".html")) return "text/html; charset=utf-8";
  if (filePath.endsWith(".json")) return "application/json; charset=utf-8";
  if (filePath.endsWith(".svg")) return "image/svg+xml";
  if (filePath.endsWith(".png")) return "image/png";
  if (filePath.endsWith(".ttf")) return "font/ttf";
  if (filePath.endsWith(".bcmap")) return "application/octet-stream";
  return "application/octet-stream";
}

function syntheticPdfBytes(total = 1, width = 595, height = 842, body = "Synthetic Receipt PDF Page") {
  const escaped = String(body).replace(/[()\\]/g, "\\$&");
  const stream = `BT /F1 12 Tf 20 20 Td (${escaped}) Tj ET`;
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    `<< /Type /Pages /Count ${total} /Kids [${Array.from({ length: total }, (_, i) => `${i + 5} 0 R`).join(" ")}] >>`,
    `<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`,
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
  ];
  for (let i = 0; i < total; i += 1) {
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
    + offsets.slice(1).map((offset) => `${String(offset).padStart(10, "0")} 00000 n \n`).join("");
  pdf += `trailer\n<< /Size ${offsets.length} /Root 1 0 R >>\nstartxref\n${xref}\n%%EOF\n`;
  return Uint8Array.from(Buffer.from(pdf, "ascii"));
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

// ---------- Bug 1: reader-links.js external close ----------
async function testBug1ReaderLinksJsdom() {
  const dom = new JSDOM(
    '<!doctype html><html><body><div id="controls"></div><div id="body"><a href="https://example.com/1" target="_blank">Link 1</a></div></body></html>',
    { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true },
  );
  try {
    const { window } = dom;
    const { document } = window;
    patchDialogPrototype(window);
    for (const a of document.querySelectorAll("a")) {
      a.getClientRects = () => [{ left: 0, top: 0, right: 80, bottom: 16, width: 80, height: 16 }];
    }
    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "reader-links.js"), "utf8"), ctx);

    const body = document.getElementById("body");
    const controls = document.getElementById("controls");
    window.morrowReaderLinks.mount(body, () => true, controls);

    const trigger = controls.querySelector(".reader-links-trigger");
    assert.ok(trigger, "trigger button should mount");
    trigger.click();

    const firstDialog = document.getElementById("reader-links-dialog");
    assert.ok(firstDialog && firstDialog.open, "first click opens reader-links-dialog");

    // Simulate external dialog.close() (e.g. dismissNonDestructiveDialogsForNotification)
    firstDialog.close();
    assert.equal(firstDialog.isConnected, false, "external dialog.close() removes closed dialog from DOM");
    assert.equal(document.getElementById("reader-links-dialog"), null, "no stale dialog remains in document");

    // Clicking trigger again must open a fresh dialog
    trigger.click();
    const reopenedDialog = document.getElementById("reader-links-dialog");
    assert.ok(reopenedDialog && reopenedDialog.open, "clicking trigger after external close reopens dialog");
    assert.notEqual(reopenedDialog, firstDialog, "reopened dialog is a fresh instance");
    assert.deepEqual(
      [...reopenedDialog.querySelectorAll("li code")].map((n) => n.textContent),
      ["https://example.com/1"],
    );

    // Negative control: delayed close on old dialog must not break an open new dialog; Escape/cancel also reopens cleanly
    reopenedDialog.dispatchEvent(new window.Event("cancel", { cancelable: true }));
    assert.equal(document.getElementById("reader-links-dialog"), null, "cancel dismisses and removes dialog");
    trigger.click();
    const thirdDialog = document.getElementById("reader-links-dialog");
    assert.ok(thirdDialog && thirdDialog.open, "reopens after cancel");
    firstDialog.dispatchEvent(new window.Event("close"));
    assert.equal(document.getElementById("reader-links-dialog"), thirdDialog, "stale close event on old dialog does not remove current dialog");
    assert.equal(thirdDialog.open, true);
    window.morrowReaderLinks.clear();

    const seeds = [];
    const webLinks = [];
    window.webkit = { messageHandlers: { morrow: {} } };
    window.morrow = {
      async openComposeWindow(seed) {
        seeds.push(JSON.parse(JSON.stringify(seed)));
        return { ok: true };
      },
      async invoke(channel, { url }) {
        assert.equal(channel, "reader:openExternalLink");
        if (url.startsWith("http:")) throw new Error("Only loopback HTTP is allowed");
        webLinks.push(url);
        return true;
      },
    };
    vm.runInContext(fs.readFileSync(path.join(root, "shared", "compose-policy.js"), "utf8"), ctx);
    const addresses = [
      "mailto:Sales+HK@example.com?subject=Quote%20%26%20lead&body=Hello%3F",
      "mailto:sales@example.com?subject=line%0D%0Abreak",
      "http://example.com/blocked",
      "javascript:void(0)",
      "mailto:Sales+HK@example.com?subject=Quote&body=Line1%0D%0ALine2%0A%09Indented%0DLine3",
      "mailto:sales@example.com?body=bad%00null",
      "mailto:sales@example.com?body=bad%0Bvt",
      "mailto:sales@example.com?body=bad%E2%80%AEbidi",
      "mailto:sales@example.com?body=bad%E2%80%A8ls",
      "mailto:sales@example.com?cc=other%09@example.com",
      "mailto:sales@example.com?bo%0Ady=hello",
    ];
    for (const address of addresses) {
      const link = document.createElement("a");
      link.setAttribute("href", address);
      link.target = "_blank";
      link.textContent = "Link";
      link.getClientRects = () => [{ width: 80, height: 16 }];
      body.append(link);
    }
    window.morrowReaderLinks.mount(body, () => true, controls);
    controls.querySelector(".reader-links-trigger").click();
    const linkDialog = document.getElementById("reader-links-dialog");
    const open = n => linkDialog.querySelector(`[aria-label="Open link ${n}"]`).click();
    const status = linkDialog.querySelector('[role="status"]');
    open(2);
    await tick();
    assert.deepEqual(seeds, [{ kind: "new", to: "Sales+HK@example.com", subject: "Quote & lead", body: "Hello?" }]);
    open(3);
    await tick();
    assert.match(status.textContent, /Invalid email link/);
    assert.equal(seeds.length, 1);
    open(4);
    await tick();
    assert.match(status.textContent, /Only loopback HTTP is allowed/);
    open(5);
    await tick();
    assert.match(status.textContent, /Unsupported link address/);
    assert.equal(linkDialog.open, true);
    // RFC 6068 multiline mailto body (%0D%0A, %0A, %0D, %09) is accepted and normalized to \n
    open(6);
    await tick();
    assert.equal(status.textContent, "");
    assert.deepEqual(seeds[1], {
      kind: "new",
      to: "Sales+HK@example.com",
      subject: "Quote",
      body: "Line1\nLine2\n\tIndented\nLine3",
    });
    // Disallowed control/format/line-separator chars in body, cc, or param name remain blocked
    for (const blockedIndex of [7, 8, 9, 10, 11, 12]) {
      open(blockedIndex);
      await tick();
      assert.match(status.textContent, /Invalid email link/, `link ${blockedIndex} must be rejected`);
    }
    assert.equal(seeds.length, 2);
    open(1);
    await tick();
    assert.deepEqual(webLinks, ["https://example.com/1"]);
    assert.equal(status.textContent, "");
    window.morrowReaderLinks.clear();
    assert.equal(document.getElementById("reader-links-dialog"), null);
  } finally {
    dom.window.close();
  }
}

// ---------- Bug 2: receipt-pdf-preview.css ----------
async function testBug2ReceiptCssStatic() {
  const css = fs.readFileSync(path.join(root, "renderer", "receipt-pdf-preview.css"), "utf8");
  assert.match(css, /grid-template-rows:\s*auto\s+auto\s+minmax\(\s*0\s*,\s*1fr\s*\)/, "body uses 3-row grid");
  assert.match(css, /#stage\s*\{[^}]*position:\s*relative\b/s, "#stage has position: relative");
  assert.match(css, /\.pdf-preview-controls[\s\S]*display:\s*flex\b/, "receipt CSS styles .pdf-preview-controls");
  assert.match(css, /\.pdf-preview-controls\s+form\b/, "receipt CSS styles .pdf-preview-controls form");
  assert.match(css, /\.pdf-preview-controls\s+input\[inputmode="numeric"\]/, "receipt CSS styles numeric page input");
  assert.match(css, /\.pdf-preview-controls\s+input\[type="search"\]/, "receipt CSS styles search input");
}

// ---------- Bug 3: pdf-preview.js jump alignment ----------
async function testBug3PdfPreviewJumpJsdom() {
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
      window.IntersectionObserver = class {
        observe() {}
        disconnect() {}
      };
      window.ResizeObserver = class {
        observe() {}
        disconnect() {}
      };

      const pages = document.getElementById("pages");
      const stage = document.getElementById("stage");
      Object.defineProperty(pages, "clientWidth", { value: 680, configurable: true });

      let scrollTopVal = 0;
      const pageHeight = 160;
      const clientHeight = 400;
      Object.defineProperty(stage, "clientHeight", { value: clientHeight, configurable: true });
      Object.defineProperty(stage, "scrollHeight", {
        get() { return pages.children.length * pageHeight; },
        configurable: true,
      });
      Object.defineProperty(stage, "scrollTop", {
        get() { return scrollTopVal; },
        set(v) {
          const max = Math.max(0, stage.scrollHeight - clientHeight);
          scrollTopVal = Math.max(0, Math.min(Number(v) || 0, max));
        },
        configurable: true,
      });

      const origCreateElement = document.createElement.bind(document);
      document.createElement = (tag) => {
        const el = origCreateElement(tag);
        if (tag === "div") {
          Object.defineProperty(el, "offsetTop", {
            get() {
              if (!el.parentElement) return 0;
              const idx = Array.prototype.indexOf.call(el.parentElement.children, el);
              return idx >= 0 ? idx * pageHeight : 0;
            },
            configurable: true,
          });
          Object.defineProperty(el, "offsetHeight", {
            get() { return el.className === "attachment-preview-page-slot" ? pageHeight : 0; },
            configurable: true,
          });
        }
        return el;
      };

      window.HTMLCanvasElement.prototype.getContext = () => new Proxy(
        { save() {}, restore() {}, scale() {}, getTransform: () => ({ a: 1, b: 0, c: 0, d: 1, e: 0, f: 0 }), measureText: () => ({ width: 10 }) },
        { get: (t, k) => (k in t ? t[k] : () => {}) },
      );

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
        const deferredPages = new Map();
        let released = false;
        const getDocument = () => ({
          destroyed: false,
          destroy: () => Promise.resolve(),
          promise: Promise.resolve({
            numPages: 24,
            async getPage(number) {
              if (!released && number >= 2 && number <= 19) {
                await new Promise((resolve) => deferredPages.set(number, resolve));
              }
              return {
                rotate: 0,
                getViewport: ({ scale }) => ({ width: 595 * scale, height: 140 * scale }),
                getTextContent: () => Promise.resolve({ items: [{ str: `Page ${number}`, hasEOL: false }] }),
                render: () => ({ promise: Promise.resolve(), cancel() {} }),
                cleanup() {},
              };
            },
          }),
        });
        Object.assign(ctx, { getDocument, PDFWorker: class {}, WorkerMessageHandler: {} });
        const source = stripModuleImports(fs.readFileSync(path.join(root, "renderer", "pdf-preview.js"), "utf8"));
        vm.runInContext(source, ctx, { filename: "pdf-preview.js" });
        window.__releaseDeferred = () => {
          released = true;
          for (let n = 2; n <= 19; n += 1) deferredPages.get(n)?.();
        };
      }

      const controller = new AbortController();
      const data = useBundle ? syntheticPdfBytes(24, 595, 140) : Uint8Array.of(1);
      await window.morrowPdf.render({ data, pages, stage, signal: controller.signal });

      const navForm = document.querySelector(".pdf-preview-controls form");
      const pageInput = navForm.querySelector('input[inputmode="numeric"]');
      pageInput.value = "20";
      navForm.dispatchEvent(new window.Event("submit", { bubbles: true, cancelable: true }));

      if (!useBundle) {
        await until(() => pages.children.length === 2, 2000, "page 20 slot inserted");
        window.__releaseDeferred();
      }
      await until(() => pages.children.length === 24, 4000, "all 24 page slots inserted");
      await tick(30);

      const expectedOffsetTop = 19 * pageHeight; // 0-indexed 19 => Page 20
      assert.equal(pageInput.value, "20", `pageInput must stay 20 (${useBundle ? "bundle" : "source"}), got ${pageInput.value}`);
      assert.ok(
        Math.abs(stage.scrollTop - expectedOffsetTop) <= 2,
        `scrollTop must remain aligned at page 20 (${expectedOffsetTop}), got ${stage.scrollTop} (${useBundle ? "bundle" : "source"})`,
      );

      // Negative control: user manually scrolls to page 1; alignment must yield and update pageInput to 1
      stage.dispatchEvent(new window.Event("wheel", { bubbles: true }));
      stage.scrollTop = 0;
      stage.dispatchEvent(new window.Event("scroll"));
      await tick(25);
      assert.equal(stage.scrollTop, 0, "user manual scroll is not fought");
      assert.equal(pageInput.value, "1", "pageInput updates to 1 after user scrolls back to top");

      controller.abort();
    } finally {
      dom.window.close();
    }
  }
}

// ---------- Bug 4: reader-quote-fold.js ----------
async function testBug4ReaderQuoteFoldJsdom() {
  const dom = new JSDOM(
    '<!doctype html><html><head><style>#shell[data-mail-layout="window"] > #reader-area { display: none; }</style></head><body><div id="shell" data-mail-layout="window"><div id="reader-area"><div id="reader"><div id="html-body" class="body is-html"></div></div></div></div><div id="plain-body" class="body is-plain"></div></body></html>',
    { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true },
  );
  try {
    const { window } = dom;
    const { document } = window;
    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "reader-quote-fold.js"), "utf8"), ctx);

    // 4a. stylePlain with leading/trailing blank lines and 4-space indented code line
    const plainText = "\n  \n> First quoted line\nReply line\n    > inner indented code\n\n\n    > code line stays unfolded\n> Second quote\n  \n";
    const plainRoot = document.getElementById("plain-body");
    const paragraphs = plainText.split(/\n\s*\n/).map((p) => p.trim()).filter(Boolean);
    for (const [idx, part] of paragraphs.entries()) {
      const p = document.createElement("p");
      p.dataset.nodeId = `n${idx}`;
      p.textContent = part;
      plainRoot.appendChild(p);
    }
    window.morrowReaderQuoteFold.mount(plainRoot, plainText);

    assert.equal(plainRoot.querySelectorAll("details.reader-quote-fold").length, 0, "no details.reader-quote-fold accordion created");
    const emptyPs = Array.from(plainRoot.querySelectorAll("p")).filter((p) => p.textContent === "");
    assert.equal(emptyPs.length, 0, "stylePlain must not create empty <p>");
    const quotedPlain = Array.from(plainRoot.querySelectorAll("blockquote.reader-quote-block"));
    assert.equal(quotedPlain.length, 2, "both quote blocks render as blockquote.reader-quote-block");
    assert.deepEqual(quotedPlain.map((q) => q.dataset.quoteDepth), ["1", "1"]);
    assert.deepEqual(quotedPlain.map((q) => q.textContent), ["First quoted line", "Second quote"]);
    const unfoldedPs = Array.from(plainRoot.querySelectorAll(":scope > p")).map((p) => p.textContent);
    assert.deepEqual(
      unfoldedPs,
      ["Reply line\n    > inner indented code", "> code line stays unfolded"],
      "4-space indented code stays unquoted and non-first line indentation is preserved",
    );

    // 4a-extra: multi-level >, >>, >>> continuous nesting, empty '>' spacer, and > >100ms guard
    const nestedRoot = document.createElement("div");
    nestedRoot.className = "body is-plain";
    const nestedText = "> Level 1\n>> Level 2\n>>> Level 3\n> Back to 1\n\n>> Upper\n>\n>> Lower\n\n> >100ms\n> >_<\n>     kept indent";
    for (const [idx, part] of nestedText.split(/\n\s*\n/).map((p) => p.trim()).filter(Boolean).entries()) {
      const p = document.createElement("p");
      p.dataset.nodeId = `n${idx}`;
      p.textContent = part;
      nestedRoot.appendChild(p);
    }
    window.morrowReaderQuoteFold.mount(nestedRoot, nestedText);
    assert.equal(nestedRoot.querySelectorAll("details").length, 0);
    assert.equal(
      Array.from(nestedRoot.querySelectorAll("p")).filter((p) => p.textContent === "").length,
      0,
      "empty quote lines must use .reader-quote-spacer, never empty <p>",
    );
    const outerQuotes = Array.from(nestedRoot.querySelectorAll(":scope > blockquote.reader-quote-block"));
    assert.equal(outerQuotes.length, 3, "three paragraphs produce three top-level outer quote blocks");
    assert.deepEqual(outerQuotes.map((q) => q.dataset.quoteDepth), ["1", "1", "1"]);
    const firstOuterChildren = Array.from(outerQuotes[0].children);
    assert.equal(firstOuterChildren[0].tagName, "P");
    assert.equal(firstOuterChildren[0].textContent, "Level 1");
    assert.equal(firstOuterChildren[0].dataset.nodeId, "n0");
    assert.equal(firstOuterChildren[1].tagName, "BLOCKQUOTE");
    assert.equal(firstOuterChildren[1].dataset.quoteDepth, "2");
    assert.equal(firstOuterChildren[1].querySelector('blockquote[data-quote-depth="3"]')?.textContent, "Level 3");
    assert.equal(firstOuterChildren[2].tagName, "P");
    assert.equal(firstOuterChildren[2].textContent, "Back to 1");
    assert.equal(firstOuterChildren[2].hasAttribute("data-node-id"), false, "split segments must not duplicate data-node-id");

    const spacerChildren = Array.from(outerQuotes[1].children);
    assert.deepEqual(spacerChildren.map((el) => el.tagName), ["BLOCKQUOTE", "DIV", "BLOCKQUOTE"]);
    assert.equal(spacerChildren[0].dataset.quoteDepth, "2");
    assert.equal(spacerChildren[0].textContent, "Upper");
    assert.equal(spacerChildren[1].className, "reader-quote-spacer");
    assert.equal(spacerChildren[2].dataset.quoteDepth, "2");
    assert.equal(spacerChildren[2].textContent, "Lower");

    assert.equal(outerQuotes[2].querySelectorAll("blockquote").length, 0, "> >100ms and > >_< stay at depth 1");
    assert.equal(outerQuotes[2].textContent, ">100ms\n>_<\n    kept indent");

    // Signature quote stays unquoted
    const sigRoot = document.createElement("div");
    const sigText = "Hi\n\n-- \n> signature quote";
    for (const part of sigText.split(/\n\s*\n/).map((p) => p.trim()).filter(Boolean)) {
      const p = document.createElement("p");
      p.textContent = part;
      sigRoot.appendChild(p);
    }
    window.morrowReaderQuoteFold.mount(sigRoot, sigText);
    assert.equal(sigRoot.querySelectorAll("details, .reader-quote-block").length, 0, "quotes after '-- ' signature marker stay unquoted");

    // 4b. styleHtml inside hidden [data-mail-layout="window"] > #reader-area
    const htmlRoot = document.getElementById("html-body");
    htmlRoot.innerHTML = [
      "<blockquote>Visible quote inside hidden reader-area</blockquote>",
      '<blockquote style="display:none">Explicit display none quote</blockquote>',
      '<blockquote style="visibility:hidden">Visibility hidden quote</blockquote>',
      '<blockquote style="opacity:0">Zero opacity quote</blockquote>',
      "<blockquote hidden>Hidden attribute quote</blockquote>",
      '<div style="display:none"><blockquote>Nested inside hidden div inside body</blockquote></div>',
    ].join("");
    window.morrowReaderQuoteFold.mount(htmlRoot, null);
    assert.equal(htmlRoot.querySelectorAll("details.reader-quote-fold").length, 0);
    const markedHtml = Array.from(htmlRoot.querySelectorAll("blockquote.reader-quote-block"));
    assert.equal(markedHtml.length, 1, "only non-hidden blockquote inside hidden reader-area gets marked");
    assert.equal(markedHtml[0].dataset.quoteDepth, "1");
    assert.equal(markedHtml[0].textContent, "Visible quote inside hidden reader-area");
    const unmarkedHtml = Array.from(htmlRoot.querySelectorAll("blockquote:not(.reader-quote-block)"));
    assert.equal(unmarkedHtml.length, 5, "all 5 hidden blockquotes remain unmarked");

    // 4b-extra: 6-level nested HTML blockquotes cycle depth 1..5,1 and mark level 6 .reader-quote-deep without <details>
    const sixRoot = document.createElement("div");
    sixRoot.className = "body is-html";
    sixRoot.innerHTML =
      "<blockquote>L1<blockquote>L2<blockquote>L3<blockquote>L4<blockquote>L5<blockquote>L6</blockquote></blockquote></blockquote></blockquote></blockquote></blockquote>";
    window.morrowReaderQuoteFold.mount(sixRoot, null);
    assert.equal(sixRoot.querySelectorAll("details").length, 0);
    const sixQuotes = Array.from(sixRoot.querySelectorAll("blockquote.reader-quote-block"));
    assert.equal(sixQuotes.length, 6);
    assert.deepEqual(sixQuotes.map((q) => q.dataset.quoteDepth), ["1", "2", "3", "4", "5", "1"]);
    assert.deepEqual(sixQuotes.map((q) => q.classList.contains("reader-quote-deep")), [false, false, false, false, false, true]);

    // 4c. Deep plain-text '>' prefix (> 16) is capped at MAX_PLAIN_QUOTE_DEPTH=16 and searchable by reader-find
    const deepDom = new JSDOM(
      '<!doctype html><html><body><div id="pane"><div id="controls"></div><div id="reader"><div id="deep-plain" class="body is-plain"></div></div></div></body></html>',
      { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true },
    );
    try {
      const { window: dWin } = deepDom;
      const { document: dDoc } = dWin;
      class Highlight extends Set {
        constructor(...ranges) {
          super(ranges);
        }
      }
      const highlightMap = new Map();
      dWin.Highlight = Highlight;
      dWin.CSS = {
        highlights: {
          set: (k, v) => highlightMap.set(k, v),
          get: (k) => highlightMap.get(k),
          delete: (k) => highlightMap.delete(k),
        },
      };
      dWin.HTMLElement.prototype.scrollIntoView = () => {};
      dWin.HTMLElement.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
      dWin.Range.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
      dWin.Range.prototype.getBoundingClientRect = () => ({ top: 0, bottom: 20, height: 20 });

      const deepCtx = deepDom.getInternalVMContext();
      vm.runInContext(fs.readFileSync(path.join(root, "renderer", "reader-quote-fold.js"), "utf8"), deepCtx);
      vm.runInContext(fs.readFileSync(path.join(root, "renderer", "reader-find.js"), "utf8"), deepCtx);

      const deepBody = dDoc.getElementById("deep-plain");
      const deepText = `${">".repeat(4000)} needle`;
      const deepP = dDoc.createElement("p");
      deepP.textContent = deepText;
      deepBody.appendChild(deepP);
      dWin.morrowReaderQuoteFold.mount(deepBody, deepText);

      const nestedQuotes = deepBody.querySelectorAll("blockquote");
      assert.ok(nestedQuotes.length > 0 && nestedQuotes.length <= 16, `expected <= 16 nested blockquotes, got ${nestedQuotes.length}`);
      assert.equal(nestedQuotes.length, 16);
      assert.equal(nestedQuotes[15].classList.contains("reader-quote-deep"), true);
      assert.equal(nestedQuotes[15].querySelector("p")?.textContent, `${">".repeat(3984)} needle`);

      dWin.morrowReaderFind.mount(dDoc.getElementById("pane"), dDoc.getElementById("controls"), deepBody, () => true);
      dDoc.querySelector("#controls button").click();
      const findForm = dDoc.querySelector("form.reader-find");
      const findInput = findForm.querySelector("input");
      findInput.value = "needle";
      findInput.dispatchEvent(new dWin.Event("input", { bubbles: true }));
      findForm.dispatchEvent(new dWin.Event("submit", { cancelable: true }));
      assert.equal(findForm.querySelector('[role="status"]').textContent, "1 of 1");
      assert.equal([...highlightMap.get("reader-find-current")][0].toString(), "needle");
      dWin.morrowReaderFind.clear();
    } finally {
      deepDom.window.close();
    }
  } finally {
    dom.window.close();
  }
}

// ---------- Bug 5: mail-html-sanitizer.js ----------
async function testBug5SanitizerJsdom() {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "https://fixture.invalid/",
    runScripts: "outside-only",
  });
  try {
    const { window } = dom;
    const { document } = window;
    const setCalls = [];
    const origCreate = document.createElement.bind(document);
    document.createElement = (tag) => {
      const el = origCreate(tag);
      if (el.style) {
        const origSet = el.style.setProperty.bind(el.style);
        el.style.setProperty = (prop, val, prio) => {
          setCalls.push([el.tagName.toLowerCase(), el.className, el.id, prop, val, prio || ""]);
          return origSet(prop, val, prio);
        };
      }
      return el;
    };

    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "mail-html-sanitizer.js"), "utf8"), ctx);
    const s = window.morrowMailSanitizer;

    // 5a. Multi-layer background/background-image with blocked url() when remoteImages=false
    setCalls.length = 0;
    const bgHost = document.createElement("div");
    s.append(
      bgHost,
      '<div id="a" style="background-image: url(\'https://cdn.example/bg.png\'), linear-gradient(to right, rgba(0, 0, 0, 0.2), #ffffff)">a</div>' +
        '<div id="b" style="background-image: linear-gradient(#111111, #222222), url(https://cdn.example/bg2.png)">b</div>' +
        '<div id="c" style="background: url(https://cdn.example/a.png) no-repeat center, #112233">c</div>' +
        '<div id="d" style="background: #ffffff url(https://good.example/a.png) no-repeat">d</div>' +
        '<div id="e" style="background-image: url(https://a.test/1.png), url(https://b.test/2.png)">e</div>',
      "received",
      { remoteImages: false },
    );

    const aCalls = setCalls.filter((c) => c[2] === "mmail-a");
    const bCalls = setCalls.filter((c) => c[2] === "mmail-b");
    const cCalls = setCalls.filter((c) => c[2] === "mmail-c");
    const dCalls = setCalls.filter((c) => c[2] === "mmail-d");
    const eCalls = setCalls.filter((c) => c[2] === "mmail-e");
    assert.deepEqual(aCalls.map((c) => [c[3], c[4]]), [["background-image", "linear-gradient(to right, rgba(0, 0, 0, 0.2), #ffffff)"]]);
    assert.deepEqual(bCalls.map((c) => [c[3], c[4]]), [["background-image", "linear-gradient(#111111, #222222)"]]);
    assert.deepEqual(cCalls.map((c) => [c[3], c[4]]), [["background", "#112233"]]);
    assert.deepEqual(dCalls.map((c) => [c[3], c[4]]), [["background", "#ffffff no-repeat"]]);
    assert.deepEqual(eCalls, [], "all blocked layers removed leaves no dangling comma declaration");

    // Positive control: remoteImages=true keeps multi-layer url() + gradient
    setCalls.length = 0;
    const bgAllowed = document.createElement("div");
    s.append(
      bgAllowed,
      '<div id="ok" style="background-image: url(https://cdn.example/bg.png), linear-gradient(#111, #222)">ok</div>',
      "received",
      { remoteImages: true },
    );
    assert.equal(setCalls.filter((c) => c[2] === "mmail-ok").length, 1);

    // 5b. scopedNames forwarded through mailStyleRules -> mailScopeSelector for saved-compose / editor-readback / mail-template
    const htmlWithScopedStyles =
      "<style>.mmail-card { color: rgb(1, 2, 3); } #mmail-hdr { background-color: rgb(4, 5, 6); } div.mmail-card span#mmail-s { font-weight: 700; }</style>" +
      '<div class="mmail-card" id="mmail-hdr"><span id="mmail-s">Styled</span></div>';
    for (const policy of ["saved-compose", "editor-readback", "mail-template"]) {
      const host = document.createElement("div");
      s.append(host, htmlWithScopedStyles, policy);
      const card = host.querySelector("div");
      const span = host.querySelector("span");
      assert.equal(card.className, "mmail-card", `${policy} preserves single .mmail- class`);
      assert.equal(card.id, "mmail-hdr", `${policy} preserves single #mmail- id`);
      assert.equal(span.id, "mmail-s", `${policy} preserves descendant #mmail- id`);
      assert.equal(card.style.getPropertyValue("color"), "rgb(1, 2, 3)", `${policy} style rule matches .mmail-card`);
      assert.equal(card.style.getPropertyValue("background-color"), "rgb(4, 5, 6)", `${policy} style rule matches #mmail-hdr`);
      assert.equal(span.style.getPropertyValue("font-weight"), "700", `${policy} combinator rule matches without double prefix`);
    }

    // Negative control: "received" policy MUST still double-prefix .mmail- to avoid spoofing internal classes
    const recvHost = document.createElement("div");
    s.append(recvHost, htmlWithScopedStyles, "received");
    const recvCard = recvHost.querySelector("div");
    assert.equal(recvCard.className, "mmail-mmail-card");
    assert.equal(recvCard.id, "mmail-mmail-hdr");
    assert.equal(recvCard.style.getPropertyValue("color"), "rgb(1, 2, 3)");

    // R14 T1: Strict HTML dir whitelist (ltr/rtl/auto) + negative injection controls + CSS direction-only guard
    const dirHost = document.createElement("div");
    const dirHtml = '<body dir="RTL"><div dir="ltr"><blockquote dir="Auto">שלום</blockquote></div></body>';
    s.append(dirHost, dirHtml, "received");
    assert.equal(dirHost.querySelector("[data-mail-body]")?.getAttribute("dir"), "rtl");
    assert.equal(dirHost.querySelector("[data-mail-body] > div")?.getAttribute("dir"), "ltr");
    assert.equal(dirHost.querySelector("blockquote")?.getAttribute("dir"), "auto");

    for (const roundTripPolicy of ["editor-readback", "saved-compose"]) {
      const rtHtml = s.serialize(dirHtml, roundTripPolicy);
      const rtDom = document.createElement("div");
      rtDom.innerHTML = rtHtml;
      assert.equal(rtDom.querySelector("[data-mail-body]")?.getAttribute("dir"), "rtl", `${roundTripPolicy} preserves body dir=rtl`);
      assert.equal(rtDom.querySelector("[data-mail-body] > div")?.getAttribute("dir"), "ltr", `${roundTripPolicy} preserves div dir=ltr`);
      assert.equal(rtDom.querySelector("blockquote")?.getAttribute("dir"), "auto", `${roundTripPolicy} preserves blockquote dir=auto`);
    }

    const badDirHost = document.createElement("div");
    s.append(
      badDirHost,
      '<p id="b1" dir="rtl; color:red">1</p>' +
        '<p id="b2" dir="javascript:alert(1)">2</p>' +
        '<p id="b3" dir=\'rtl" onclick="evil()\'>3</p>' +
        '<p id="b4" dir="inherit">4</p>' +
        '<p id="b5" dir="">5</p>' +
        '<br dir="rtl"><hr dir="rtl"><img src="https://example.com/a.png" dir="rtl" alt="pic">' +
        '<p id="c1" style="direction: evil; unicode-bidi: bidi-override; writing-mode: vertical-rl">bad-css</p>' +
        '<p id="c2" style="direction: rtl">good-css</p>',
      "received",
      { remoteImages: true },
    );
    for (const id of ["mmail-b1", "mmail-b2", "mmail-b3", "mmail-b4", "mmail-b5"]) {
      assert.equal(badDirHost.querySelector(`#${id}`)?.getAttribute("dir"), null, `rejected invalid dir on #${id}`);
    }
    assert.equal(badDirHost.querySelector("br")?.getAttribute("dir"), null, "<br> must not receive dir");
    assert.equal(badDirHost.querySelector("hr")?.getAttribute("dir"), null, "<hr> must not receive dir");
    assert.equal(badDirHost.querySelector("img")?.getAttribute("dir"), null, "<img> must not receive dir");
    const c1 = badDirHost.querySelector("#mmail-c1");
    assert.equal(c1?.style.getPropertyValue("direction"), "", "invalid CSS direction is rejected");
    assert.equal(c1?.style.getPropertyValue("unicode-bidi"), "", "unicode-bidi remains blocked");
    assert.equal(c1?.style.getPropertyValue("writing-mode"), "", "writing-mode remains blocked");
    assert.equal(badDirHost.querySelector("#mmail-c2")?.style.getPropertyValue("direction"), "rtl", "valid CSS direction:rtl is kept");

    const preParsedDoc = document.implementation.createHTMLDocument("");
    preParsedDoc.body.setAttribute("dir", "rtl");
    preParsedDoc.body.innerHTML = "<p>x</p>";
    const preParsedTarget = document.createElement("div");
    s.append(preParsedTarget, preParsedDoc.body, "received");
    assert.equal(preParsedTarget.getAttribute("dir"), null, "applyBodyAttributes must not pollute host container dir");

    // R14 T2: 4-pass cascade preserved while stripping DOM inline !important privilege
    setCalls.length = 0;
    const cascadeHost = document.createElement("div");
    s.append(
      cascadeHost,
      '<style>p { color: rgb(10, 20, 30) !important; margin: 12px; }</style>' +
        '<p style="color: rgb(99, 88, 77); margin: 4px;">t</p>',
      "received",
    );
    const pCascade = cascadeHost.querySelector("p");
    assert.equal(pCascade.style.getPropertyValue("color"), "rgb(10, 20, 30)");
    assert.equal(pCascade.style.getPropertyValue("margin"), "4px");
    for (let i = 0; i < pCascade.style.length; i += 1) {
      const prop = pCascade.style.item(i);
      assert.equal(pCascade.style.getPropertyPriority(prop), "", `no DOM !important allowed on ${prop}`);
    }

    const inlineImpHost = document.createElement("div");
    s.append(
      inlineImpHost,
      '<style>p { color: rgb(10, 20, 30) !important; }</style>' +
        '<p style="color: rgb(1, 2, 3) !important;">t</p>',
      "received",
    );
    const pInlineImp = inlineImpHost.querySelector("p");
    assert.equal(pInlineImp.style.getPropertyValue("color"), "rgb(1, 2, 3)");
    assert.equal(pInlineImp.style.getPropertyPriority("color"), "");

    const edEl = document.createElement("div");
    s.applyEditorStyle(edEl, "color: rgb(5, 6, 7) !important; font-weight: 700;");
    assert.equal(edEl.style.getPropertyValue("color"), "rgb(5, 6, 7)");
    assert.equal(edEl.style.getPropertyPriority("color"), "");
    assert.equal(edEl.style.getPropertyValue("font-weight"), "700");

    // R18-W3: Remote image URLs with ordinary spaces in path/query/hash
    const spaceOnHost = document.createElement("div");
    const spaceOnReport = s.append(
      spaceOnHost,
      '<img src="https://fixture.invalid/Quarter 4.png" alt="Q4" width="120" height="80">' +
        '<img src="https://fixture.invalid/Quarter%204.png" alt="Q4 Encoded">' +
        '<img src="https://fixture.invalid/dir/Q 4.png?label=Final Report#fig 1" alt="QuerySpace">',
      "received",
      { remoteImages: true },
    );
    const renderedImgs = Array.from(spaceOnHost.querySelectorAll("img"));
    assert.equal(renderedImgs.length, 3);
    assert.equal(renderedImgs[0].getAttribute("src"), "https://fixture.invalid/Quarter%204.png");
    assert.equal(renderedImgs[1].getAttribute("src"), "https://fixture.invalid/Quarter%204.png");
    assert.equal(renderedImgs[2].getAttribute("src"), "https://fixture.invalid/dir/Q%204.png?label=Final%20Report#fig%201");
    assert.equal(spaceOnReport.blockedRemoteImages, 0);
    assert.equal(spaceOnReport.unsupportedImages, 0);

    const spaceOffHost = document.createElement("div");
    const spaceOffReport = s.append(
      spaceOffHost,
      '<img src="https://fixture.invalid/Quarter 4.png" alt="Q4" width="120" height="80">' +
        '<img src="https://fixture.invalid/Quarter%204.png" alt="Q4 Encoded">',
      "received",
      { remoteImages: false },
    );
    assert.equal(spaceOffHost.querySelectorAll("img").length, 0);
    assert.equal(spaceOffReport.blockedRemoteImages, 2);
    assert.equal(spaceOffReport.unsupportedImages, 0);
    assert.equal(spaceOffHost.querySelectorAll(".mail-image-hold").length, 1);

    const previewHost = document.createElement("div");
    const previewReport = s.append(
      previewHost,
      '<img src="https://fixture.invalid/Quarter 4.png" alt="Q4">',
      "send-preview",
      { remoteImages: true },
    );
    assert.equal(previewHost.querySelectorAll("img").length, 0);
    assert.equal(previewReport.blockedRemoteImages, 1);
    assert.equal(previewReport.unsupportedImages, 0);

    // Control characters, non-ASCII whitespace, authority spaces, and dangerous schemes remain rejected
    for (const badSrc of [
      "javascript:alert(1)",
      "vbscript:msgbox(1)",
      "data:image/svg+xml;base64,PHN2Zz4=",
      "https://fixture.invalid/Quarter\n4.png",
      "https://fixture.invalid/Quarter\r\n4.png",
      "https://fixture.invalid/Quarter\t4.png",
      "https://fixture.invalid/Quarter\u00074.png",
      "https://fixture.invalid/Quarter\u007f4.png",
      "https://fixture.invalid/Quarter\u00a04.png",
      "https://fixture .invalid/Quarter 4.png",
    ]) {
      const badHost = document.createElement("div");
      const badReport = s.append(badHost, `<img src="${badSrc}" alt="Bad">`, "received", { remoteImages: true });
      assert.equal(badHost.querySelectorAll("img").length, 0, `JSDOM must reject ${JSON.stringify(badSrc)}`);
      assert.equal(badReport.blockedRemoteImages, 0, `JSDOM must not count blocked for ${JSON.stringify(badSrc)}`);
      assert.equal(badReport.unsupportedImages, 1, `JSDOM must count unsupported for ${JSON.stringify(badSrc)}`);
    }
    // Pre-parsed DOM node with literal NUL (\u0000) bypasses HTML5 U+FFFD replacement and must still be rejected
    const nulFrag = document.createDocumentFragment();
    const nulImg = document.createElement("img");
    nulImg.setAttribute("src", "https://fixture.invalid/Quarter\u00004.png");
    nulFrag.appendChild(nulImg);
    const nulHost = document.createElement("div");
    const nulReport = s.append(nulHost, nulFrag, "received", { remoteImages: true });
    assert.equal(nulHost.querySelectorAll("img").length, 0, "DOM NUL in src must be rejected");
    assert.equal(nulReport.blockedRemoteImages, 0);
    assert.equal(nulReport.unsupportedImages, 1);

    // ReDoS regression: linear ASCII space trim + length cap rejects 60k-space src/href in milliseconds
    const hugeSpaceUrl = "https://fixture.invalid/" + " ".repeat(60000) + "x.png";
    const redosStart = performance.now();
    assert.equal(s.href(hugeSpaceUrl), "");
    const redosHost = document.createElement("div");
    const redosReport = s.append(
      redosHost,
      `<img src="${hugeSpaceUrl}" alt="Huge"><a href="${hugeSpaceUrl}">Link</a>`,
      "received",
      { remoteImages: true },
    );
    const redosElapsedMs = performance.now() - redosStart;
    assert.ok(redosElapsedMs < 500, `JSDOM ReDoS guard failed: took ${redosElapsedMs.toFixed(1)}ms`);
    assert.equal(redosHost.querySelectorAll("img").length, 0);
    assert.equal(redosHost.querySelectorAll("a").length, 0);
    assert.equal(redosReport.blockedRemoteImages, 0);
    assert.equal(redosReport.unsupportedImages, 1);

    // Valid wrapped base64 raster data URL still renders
    const dataHost = document.createElement("div");
    const dataReport = s.append(
      dataHost,
      '<img src="data:image/png;base64,iVBORw0KGgo=\nAAAA" alt="Inline">',
      "received",
      { remoteImages: false },
    );
    assert.equal(dataHost.querySelectorAll("img").length, 1);
    assert.equal(dataHost.querySelector("img").getAttribute("src"), "data:image/png;base64,iVBORw0KGgo=AAAA");
    assert.equal(dataReport.blockedRemoteImages, 0);
    assert.equal(dataReport.unsupportedImages, 0);

    // PERF-W3 (JSDOM): Two-part selector index accuracy, normal commercial retention, received budget/rule caps, zero security regression
    const perfNormHost = document.createElement("div");
    perfNormHost.className = "body is-html";
    let perfQsaCount = 0;
    const origNormQsa = perfNormHost.querySelectorAll.bind(perfNormHost);
    perfNormHost.querySelectorAll = (sel) => {
      perfQsaCount += 1;
      return origNormQsa(sel);
    };
    const commercialRules = Array.from({ length: 120 }, (_, i) => `.c${i % 30} td { color: rgb(31, 41, 55); padding: 6px 10px; }`).join("\n");
    const commercialRows = Array.from({ length: 60 }, (_, r) =>
      `<tr class="c${r % 30}"><td style="font-size:14px"><span class="badge">R${r}</span></td><td>$10</td></tr>`,
    ).join("");
    const commercialReport = s.append(
      perfNormHost,
      `<style>${commercialRules}\n.main .badge { font-weight: 700; }\ntr.c0 td { background-color: rgb(245, 247, 250); }</style>` +
        `<table class="main"><tbody>${commercialRows}</tbody></table>`,
      "received",
    );
    assert.equal(commercialReport.formattingLimited, false, "normal commercial HTML mail must not trip formattingLimited");
    assert.equal(perfQsaCount, 0, "two-part descendant rules in commercial mail must skip querySelectorAll");
    assert.equal(origNormQsa("td")[0].style.getPropertyValue("color"), "rgb(31, 41, 55)");
    assert.equal(origNormQsa("td")[0].style.getPropertyValue("background-color"), "rgb(245, 247, 250)");
    assert.equal(origNormQsa("td")[0].style.getPropertyValue("font-size"), "14px");
    assert.equal(origNormQsa(".mmail-badge")[0].style.getPropertyValue("font-weight"), "700");

    // Multi-block >600 rule cap sets formattingLimited on received policy
    const multiRuleBlock = Array.from({ length: 250 }, (_, i) => `.mb${i} { color: rgb(1, 2, 3); }`).join("");
    const multiRuleHost = document.createElement("div");
    const multiRuleReport = s.append(
      multiRuleHost,
      `<style>${multiRuleBlock}</style><style>${multiRuleBlock}</style><style>${multiRuleBlock}</style><p class="mb0">x</p>`,
      "received",
    );
    assert.equal(multiRuleReport.formattingLimited, true);
    assert.equal(multiRuleHost.querySelector("p").style.getPropertyValue("color"), "rgb(1, 2, 3)");

    // Giant 2,500-row / 300-rule received mail caps styles cleanly, reports formattingLimited, and enforces security allowlist
    const giantRules = Array.from({ length: 300 }, (_, i) =>
      i % 3 === 0
        ? ".row td { color: rgb(34, 51, 68); padding: 4px 8px; font-size: 13px; }"
        : i % 3 === 1
          ? ".tbl .cell { background-color: rgb(250, 250, 250); border-bottom: 1px solid rgb(238, 238, 238); }"
          : ".row .lbl { font-weight: 600; color: rgb(17, 34, 51); }",
    ).join("\n");
    const giantRows = '<tr class="row"><td class="cell"><span class="lbl">Item</span></td><td class="cell">Desc</td><td class="cell">$12</td></tr>'.repeat(2500);
    const giantHost = document.createElement("div");
    const giantReport = s.append(
      giantHost,
      `<style>${giantRules}</style><table class="tbl"><tbody>${giantRows}</tbody></table>` +
        `<script>window.__xss = 1;</script><img src="https://tracker.invalid/px.png" alt="px">`,
      "received",
      { remoteImages: false },
    );
    assert.equal(giantReport.formattingLimited, true);
    assert.equal(giantReport.blockedRemoteImages, 1);
    assert.equal(giantHost.querySelectorAll("tr").length, 2500);
    assert.equal(giantHost.querySelector("td").style.getPropertyValue("color"), "rgb(34, 51, 68)");
    assert.equal(giantHost.querySelectorAll("script").length, 0);
    assert.equal(giantHost.querySelectorAll("img").length, 0);
  } finally {
    dom.window.close();
  }
}

// ---------- Bug 6: reader-presentation.js ----------
async function testBug6ReaderPresentationJsdom() {
  const dom = new JSDOM(
    '<!doctype html><html><head><style>div, p { display: block; } a, img, span, br { display: inline; }</style></head><body><div id="controls"></div><div id="body" class="body is-html">' +
      'Intro prose before image.<br>' +
      '<img id="solo-img" src="https://example.com/wide.png" width="900" height="300" alt="Wide">' +
      '<br>Middle prose.<br>' +
      '<a id="img-link" href="https://example.com/target"><img id="linked-img" src="https://example.com/banner.png" width="900" height="200" alt="Banner"></a>' +
      '<br>Closing prose with <a id="text-link" href="https://example.com/doc">inline text link</a>.' +
      '<div id="mixed-box">Box lead <img id="inner-img" src="https://example.com/in.png" width="800" height="100"> box tail</div>' +
      "</div></body></html>",
    { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true },
  );
  try {
    const { window } = dom;
    const { document } = window;
    window.localStorage.setItem("morrow.readerComfortableWidth", "1");
    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "reader-presentation.js"), "utf8"), ctx);

    const controls = document.getElementById("controls");
    const body = document.getElementById("body");
    const present = window.morrowReaderPresentation.mount(controls, () => "");
    present(body);

    for (const id of ["solo-img", "img-link", "linked-img", "inner-img"]) {
      const node = document.getElementById(id);
      assert.equal(node.closest(".reader-direct-prose"), null, `#${id} must NOT be wrapped in .reader-direct-prose`);
      assert.equal(node.closest(".reader-prose"), null, `#${id} must NOT be constrained inside .reader-prose`);
    }
    const textLink = document.getElementById("text-link");
    assert.ok(textLink.closest(".reader-direct-prose"), "plain inline text link stays wrapped in .reader-direct-prose");
    const proseTexts = Array.from(body.querySelectorAll(".reader-direct-prose")).map((el) => el.textContent.trim());
    assert.ok(proseTexts.some((t) => t.includes("Intro prose before image.")));
    assert.ok(proseTexts.some((t) => t.includes("Middle prose.")));
    assert.ok(proseTexts.some((t) => t.includes("Closing prose with inline text link.")));
    assert.ok(proseTexts.some((t) => t === "Box lead"));
    assert.ok(proseTexts.some((t) => t === "box tail"));
  } finally {
    dom.window.close();
  }
}

// ---------- Bug 7: reader-navigation.js ----------
async function testBug7ReaderNavigationJsdom() {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "https://fixture.invalid/",
    runScripts: "outside-only",
  });
  try {
    const { window } = dom;
    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "reader-navigation.js"), "utf8"), ctx);

    const { history } = window.morrowReaderNavigation;
    const msg = (id) => ({ accountId: "a1", id, navigation: 1 });

    // 1. Empty list sets cursor = -1
    const h1 = history();
    const a1 = msg("m1");
    h1.record(a1);
    h1.remove(a1);
    assert.equal(h1.current(), undefined);
    assert.equal(h1.target(-1), undefined);
    assert.equal(h1.target(1), undefined);
    const x1 = msg("mx");
    h1.record(x1);
    assert.equal(h1.current(), x1);
    assert.equal(h1.target(-1), undefined);

    // 2. Removing last entry when index === cursor falls back to previous (no out-of-bounds cursor)
    const h2 = history();
    const a2 = msg("a2"), b2 = msg("b2");
    h2.record(a2);
    h2.record(b2);
    h2.remove(b2);
    assert.equal(h2.current(), a2, "removing last current entry falls back to previous entry");
    assert.equal(h2.target(-1), undefined);
    assert.equal(h2.target(1), undefined);

    // 3. Removing index === cursor with Forward entry does NOT silently promote Forward to current or Back
    const h3 = history();
    const a3 = msg("a3"), b3 = msg("b3"), c3 = msg("c3"), d3 = msg("d3");
    h3.record(a3);
    h3.record(b3);
    h3.record(c3);
    h3.arrive(b3); // cursor = 1 (Back=a3, Current=b3, Forward=c3)
    h3.remove(b3);
    assert.equal(h3.current(), a3, "current falls back to Back entry a3, not Forward c3");
    assert.equal(h3.target(-1), undefined, "no duplicate Back");
    assert.equal(h3.target(1), c3, "c3 remains Forward only");
    h3.record(d3); // truncates forward c3 and pushes d3
    assert.equal(h3.current(), d3);
    assert.equal(h3.target(-1), a3, "Forward c3 was never promoted into Back stack");
    assert.equal(h3.target(1), undefined);

    // 4. Removing index === 0 === cursor when Forward exists sets cursor = -1 (does not promote Forward)
    const h4 = history();
    const b4 = msg("b4"), c4 = msg("c4");
    h4.record(b4);
    h4.record(c4);
    h4.arrive(b4); // cursor = 0 (no Back, Current=b4, Forward=c4)
    h4.remove(b4);
    assert.equal(h4.current(), undefined, "no Back fallback exists; cursor becomes -1");
    assert.equal(h4.target(-1), undefined);
    assert.equal(h4.target(1), c4, "Forward target c4 remains accessible via target(1)");
  } finally {
    dom.window.close();
  }
}

// ---------- Bug 8: attachment-data-preview.js ----------
async function testBug8AttachmentDataPreviewJsdom() {
  const dom = new JSDOM(
    '<!doctype html><html><body><div id="attachment-preview-data" hidden></div><p id="attachment-preview-status" hidden></p></body></html>',
    { url: "https://fixture.invalid/", runScripts: "outside-only" },
  );
  try {
    const { window } = dom;
    const { document } = window;
    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "attachment-data-preview.js"), "utf8"), ctx);

    const panel = document.getElementById("attachment-preview-data");
    const status = document.getElementById("attachment-preview-status");

    window.morrowAttachmentDataPreview.render({ type: "csv", columns: 2, total: 1, rows: [["A", "1"]] }, status);
    assert.equal(panel.querySelectorAll("table").length, 1);
    assert.match(status.textContent, /Showing 1 of 1 rows/);

    // Repeated render without clear() must replace old table instead of stacking tables
    window.morrowAttachmentDataPreview.render({ type: "tsv", columns: 2, total: 2, rows: [["B", "2"], ["C", "3"]], shortened: true }, status);
    assert.equal(panel.querySelectorAll("table").length, 1, "repeated render() must not stack multiple tables");
    assert.equal(panel.querySelector("caption").textContent, "TSV · Delimiter: tab");
    assert.match(status.textContent, /Showing 2 of 2 rows.*32 columns/);

    // status == null / undefined must not throw
    window.morrowAttachmentDataPreview.render({ type: "zip", entries: [{ name: "a.txt", bytes: 42 }] }, null);
    assert.equal(panel.querySelectorAll("table").length, 1);
    assert.equal(panel.querySelector("caption").textContent, "ZIP directory");
    window.morrowAttachmentDataPreview.render({ type: "zip", entries: [{ name: "b.txt", bytes: 7 }] }, undefined);
    assert.equal(panel.querySelectorAll("table").length, 1);
    assert.equal(panel.querySelector("tbody td").textContent, "b.txt");
  } finally {
    dom.window.close();
  }
}

async function runOfflineTests() {
  await testBug1ReaderLinksJsdom();
  await testBug2ReceiptCssStatic();
  await testBug3PdfPreviewJumpJsdom();
  await testBug4ReaderQuoteFoldJsdom();
  await testBug5SanitizerJsdom();
  await testBug6ReaderPresentationJsdom();
  await testBug7ReaderNavigationJsdom();
  await testBug8AttachmentDataPreviewJsdom();
  console.log("r12-w1-reader-preview-fixes-ok (8/8 JSDOM fixes verified)");
}

// ---------- Live Headless Chrome CDP Verification ----------
function findChrome() {
  return resolveChromiumExecutable({ required: false }) || null;
}

function startStaticServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const cleanUrl = decodeURIComponent((req.url || "/").split("?")[0]);
      if (cleanUrl === "/favicon.ico") {
        res.writeHead(204);
        res.end();
        return;
      }
      if ((req.url || "") === "/__fixture/Quarter%204.png") {
        res.writeHead(200, { "Content-Type": "image/png" });
        res.end(Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/lvkAAAAASUVORK5CYII=", "base64"));
        return;
      }
      if (cleanUrl === "/renderer/features-catalog.js" && !fs.existsSync(path.join(root, "renderer", "features-catalog.js"))) {
        res.writeHead(200, { "Content-Type": "text/javascript; charset=utf-8" });
        res.end("");
        return;
      }
      const rel = cleanUrl === "/" ? "renderer/index.html" : cleanUrl.replace(/^\/+/, "");
      const target = path.resolve(root, rel);
      if (!target.startsWith(root + path.sep) && target !== root) {
        res.writeHead(403);
        res.end("Forbidden");
        return;
      }
      fs.readFile(target, (err, body) => {
        if (err) {
          res.writeHead(404);
          res.end("Not found");
          return;
        }
        res.writeHead(200, { "Content-Type": contentTypeFor(target) });
        res.end(body);
      });
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, baseUrl: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function connectCdp(chromePath) {
  const session = launchCdpBrowser({
    executablePath: chromePath,
    args: [
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--remote-debugging-port=0",
      "about:blank",
    ],
    profilePrefix: "morrow-cdp-r12w1-",
    spawnOptions: { stdio: ["ignore", "pipe", "pipe"] },
  });
  const { chrome, userDataDir } = session;
  let ws = null;
  try {
    const wsUrl = await waitForDevToolsUrl({ child: chrome, userDataDir, timeoutMs: 15000 });

    const targetRes = await fetch(`${wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "")}/json/new?about:blank`, { method: "PUT" });
    const target = await targetRes.json();
    ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  const errors = [];
  ws.addEventListener("message", (event) => {
    const msg = JSON.parse(event.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
      else resolve(msg.result);
    } else if (msg.method === "Runtime.exceptionThrown") {
      errors.push(msg.params?.exceptionDetails?.text || "Runtime.exceptionThrown");
    } else if (msg.method === "Log.entryAdded" && msg.params?.entry?.level === "error") {
      errors.push(msg.params.entry.text);
    }
  });

  const cdp = (method, params = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const evalPage = async (expression) => {
    const res = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (res.exceptionDetails) {
      throw new Error(`CDP eval error: ${res.exceptionDetails.exception?.description || res.exceptionDetails.text}`);
    }
    return res.result?.value;
  };
  await cdp("Page.enable");
  await cdp("Runtime.enable");
  await cdp("Log.enable");
  return { session, chrome, ws, userDataDir, cdp, evalPage, errors };
  } catch (err) {
    try { ws?.close(); } catch {}
    await session.close();
    throw err;
  }
}

async function runCdpTests() {
  const chromePath = findChrome();
  if (!chromePath) {
    throw new Error("Headless Chrome binary not found for --cdp run");
  }
  const { server, baseUrl } = await startStaticServer();
  let session, ws;
  const cleanup = async () => {
    try { ws?.close(); } catch {}
    try { server.close(); } catch {}
    try { await session?.close(); } catch {}
  };
  let cdp, evalPage, errors;
  try {
    ({ session, ws, cdp, evalPage, errors } = await connectCdp(chromePath));
  } catch (err) {
    await cleanup();
    throw err;
  }

  try {
    await cdp("Emulation.setDeviceMetricsOverride", { width: 1440, height: 900, deviceScaleFactor: 1, mobile: false });

    // Part 1: Full Main App index.html in live Chromium (Bugs 1, 4, 5, 6, 7, 8)
    const s1 = await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        localStorage.setItem("morrow.readerComfortableWidth", "1");
        const listeners = new Map();
        const wideImgData = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        window.__wideImgData = wideImgData;
        window.__emails = {
          "m-rich": {
            id: "m-rich", accountId: "imap1", folderId: "INBOX", subject: "Rich Quote & Links",
            from: "sender@example.test", to: ["me@imap.test"], bodyEpoch: 1, bodyComplete: true,
            htmlBody:
              '<style>.mmail-box { color: rgb(11, 22, 33); }</style>' +
              '<div>Lead text before wide image.<br>' +
              '<img id="direct-wide" src="' + wideImgData + '" width="820" height="120" style="width:820px;height:120px" alt="Banner">' +
              '<br>Between images.<br>' +
              '<a id="linked-wide-a" href="https://example.com/promo"><img id="linked-wide" src="' + wideImgData + '" width="820" height="120" style="width:820px;height:120px" alt="Promo"></a>' +
              '<br>After images.</div>' +
              '<div style="background-image: url(\\'https://cdn.example/block.png\\'), linear-gradient(rgb(10, 20, 30), rgb(40, 50, 60))" id="bg-test">Fallback grad</div>' +
              '<blockquote><p>Quoted reply in HTML</p></blockquote>',
            textBody: "Fallback plain",
          },
          "m-plain": {
            id: "m-plain", accountId: "imap1", folderId: "INBOX", subject: "Plain Quote",
            from: "sender2@example.test", to: ["me@imap.test"], bodyEpoch: 1, bodyComplete: true,
            textBody: "\\n  \\n> Quoted start\\nMiddle text\\n\\n\\n    > Indented code\\n> Quoted end\\n  \\n",
          },
          "m-nested-html": {
            id: "m-nested-html", accountId: "imap1", folderId: "INBOX", subject: "Nested HTML Quotes",
            from: "corp@example.test", to: ["me@imap.test"], bodyEpoch: 1, bodyComplete: true,
            htmlBody:
              "<div>Top reply</div>" +
              '<blockquote style="margin-left:40px;border-left:1px solid #ccc">' +
                "<p>Level 1 quote</p>" +
                '<blockquote style="margin-left:40px;border-left:1px solid #ccc">' +
                  "<p>Level 2 quote</p>" +
                  '<blockquote style="margin-left:40px;border-left:1px solid #ccc">' +
                    "<p>Level 3 quote</p>" +
                    '<blockquote style="margin-left:40px;border-left:1px solid #ccc">' +
                      "<p>Enterprise Level 4 Body</p>" +
                      '<p><a href="https://example.com/deep-quote">Deep Quote Link</a></p>' +
                    "</blockquote>" +
                  "</blockquote>" +
                "</blockquote>" +
              "</blockquote>",
            textBody: "Fallback nested plain",
          },
          "m-nested-plain": {
            id: "m-nested-plain", accountId: "imap1", folderId: "INBOX", subject: "Nested Plain Quotes",
            from: "plain@example.test", to: ["me@imap.test"], bodyEpoch: 1, bodyComplete: true,
            textBody: "> Level 1\\n>> Level 2\\n>>> Level 3\\n> Back to 1\\n\\n> >100ms",
          },
          "m-five-quote": {
            id: "m-five-quote", accountId: "imap1", folderId: "INBOX", subject: "Five Level Quote",
            from: "hc@example.test", to: ["me@imap.test"], bodyEpoch: 1, bodyComplete: true,
            htmlBody: "<blockquote>L1<blockquote>L2<blockquote>L3<blockquote>L4<blockquote>L5</blockquote></blockquote></blockquote></blockquote></blockquote>",
            textBody: "L1..L5",
          },
          "m-important-ltr": {
            id: "m-important-ltr", accountId: "imap1", folderId: "INBOX", subject: "Important LTR Quote",
            from: "ltr@example.test", to: ["me@imap.test"], bodyEpoch: 1, bodyComplete: true,
            htmlBody: '<blockquote style="border: 3px solid rgb(204, 204, 204) !important; margin: 30px !important; padding: 20px !important; border-radius: 8px !important;">LTR quote</blockquote>',
            textBody: "LTR quote",
          },
          "m-important-rtl": {
            id: "m-important-rtl", accountId: "imap1", folderId: "INBOX", subject: "Important RTL Quote",
            from: "rtl@example.test", to: ["me@imap.test"], bodyEpoch: 1, bodyComplete: true,
            htmlBody: '<div dir="rtl"><blockquote style="border-left: 3px solid rgb(204, 204, 204) !important; margin: 30px !important; padding: 20px !important;">اقتباس</blockquote></div>',
            textBody: "اقتباس",
          },
        };
        window.morrow = {
          on(ch, fn) { listeners.set(ch, fn); },
          removeListener() {},
          emit(ch, p) { listeners.get(ch)?.(p); },
          invoke: async (ch, p) => {
            if (ch === "mail:listAccounts") {
              return {
                success: true,
                data: [{
                  id: "imap1", email: "me@imap.test", platform: "imap", mailTransport: "imap", bodyEpoch: 1,
                  folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox", total: Object.keys(window.__emails).length }], more: [] },
                }],
              };
            }
            if (ch === "mail:listFromCache") {
              const rows = Object.values(window.__emails);
              return { success: true, data: { emails: rows, total: rows.length, initialSyncDone: true } };
            }
            if (ch === "mail:openEmail") {
              const e = window.__emails[p.emailId] || window.__emails["m-rich"];
              return { success: true, data: { email: e, threadMessages: [e] } };
            }
            if (ch === "mail:takeNotificationTarget") return { success: true, data: null };
            if (ch === "mail:markReadBatch") return { success: true, data: { outcomes: [{ id: p.ids?.[0] || "m-rich", status: "completed" }], pending: [] } };
            if (ch === "mail:listSnoozed" || ch === "mail:listScheduled" || ch === "mail:localFolders") return { success: true, data: [] };
            if (ch === "morrow:configGetMailView") return { layout: "bottom", listHeight: 220 };
            if (ch === "morrow:configGetAutoLoadRemoteImages") return false;
            if (ch === "morrow:configGetConversationViewEnabled" || ch === "morrow:configGetShowFolderChips" || ch === "morrow:configGetSnoozeEffective") return true;
            if (ch === "morrow:configGetSidebarCollapsedFolders" || ch === "morrow:configGetSidebarAccountFoldersExpanded") return {};
            if (ch === "morrow:configGetAccent") return "#193C34";
            if (ch === "config:getTheme") return "light";
            if (ch === "morrow:configGetUndoSendDelaySeconds") return 30;
            if (ch === "morrow:configGetSyncHorizonDays" || ch === "morrow:configGetDefaultScheduleDelayMinutes") return 0;
            if (ch === "morrow:configGetComposeQuoteWidth") return 420;
            if (ch === "morrow:configGetTranslateTargetLanguage") return "en";
            if (ch === "morrow:configGetTimeFormat" || ch === "morrow:configGetDateFormat") return "system";
            return { success: true, data: {} };
          },
        };
      })();`,
    });

    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
    await tick(700);

    const mainRes = await evalPage(`(async () => {
      await openMessage("m-rich", true);
      await new Promise(r => setTimeout(r, 80));

      // Bug 1: Open reader-links-dialog, dismiss via dismissNonDestructiveDialogsForNotification(), then reopen
      const trigger = document.querySelector("#reader .reader-links-trigger");
      trigger.click();
      const firstDlg = document.getElementById("reader-links-dialog");
      const firstOpen = !!(firstDlg && firstDlg.open);
      dismissNonDestructiveDialogsForNotification();
      // Test immediate synchronous reopen right after dialog.close() AND after macrotask close event
      const openStateAfterDismiss = firstDlg.open;
      await new Promise(r => setTimeout(r, 30));
      const domCountAfterClose = document.querySelectorAll("#reader-links-dialog").length;
      trigger.click();
      const secondDlg = document.getElementById("reader-links-dialog");
      const secondOpen = !!(secondDlg && secondDlg.open);
      secondDlg?.querySelector("header button")?.click();
      await new Promise(r => setTimeout(r, 20));

      // Bug 5a in real Chromium CSSOM
      const bgEl = document.getElementById("mmail-bg-test");
      const bgComputed = bgEl ? getComputedStyle(bgEl).backgroundImage : "";

      // Bug 5b in real Chromium CSSOM (saved-compose, editor-readback, mail-template)
      const scHost = document.createElement("div");
      window.morrowMailSanitizer.append(
        scHost,
        '<style>.mmail-card { color: rgb(12, 34, 56); } #mmail-p { background-color: rgb(200, 210, 220); }</style>' +
          '<div class="mmail-card" id="mmail-p">Saved</div>',
        "saved-compose",
      );
      document.body.appendChild(scHost);
      const scEl = scHost.firstElementChild;
      const scInfo = {
        cls: scEl.className,
        id: scEl.id,
        color: getComputedStyle(scEl).color,
        bg: getComputedStyle(scEl).backgroundColor,
      };
      scHost.remove();

      // R18-W3 in real Chromium: spaces in valid remote image URLs & remote opt-out / send-preview blocking
      const origin = window.location.origin;
      const imgOnHost = document.createElement("div");
      const imgOnRep = window.morrowMailSanitizer.append(
        imgOnHost,
        '<img src="' + origin + '/__fixture/Quarter 4.png" alt="Q4"><img src="' + origin + '/__fixture/Quarter%204.png" alt="Q4E">',
        "received",
        { remoteImages: true },
      );
      await Promise.all([...imgOnHost.querySelectorAll("img")].map((img) => (
        img.complete
          ? Promise.resolve()
          : new Promise((resolve) => { img.addEventListener("load", resolve, { once: true }); img.addEventListener("error", resolve, { once: true }); })
      )));
      const imgOffHost = document.createElement("div");
      const imgOffRep = window.morrowMailSanitizer.append(
        imgOffHost,
        '<img src="' + origin + '/__fixture/Quarter 4.png" alt="Q4" width="120" height="80">',
        "received",
        { remoteImages: false },
      );
      const imgSendHost = document.createElement("div");
      const imgSendRep = window.morrowMailSanitizer.append(
        imgSendHost,
        '<img src="' + origin + '/__fixture/Quarter 4.png" alt="Q4">',
        "send-preview",
        { remoteImages: true },
      );
      const imgBadHost = document.createElement("div");
      const imgBadRep = window.morrowMailSanitizer.append(
        imgBadHost,
        '<img src="javascript:alert(1)" alt="JS"><img src="https://fixture.invalid/Quarter\\t4.png" alt="Tab">',
        "received",
        { remoteImages: true },
      );
      const hugeUrl = "https://fixture.invalid/" + " ".repeat(60000) + "x.png";
      const redosT0 = performance.now();
      const hugeHref = window.morrowMailSanitizer.href(hugeUrl);
      const imgRedosHost = document.createElement("div");
      const imgRedosRep = window.morrowMailSanitizer.append(
        imgRedosHost,
        '<img src="' + hugeUrl + '" alt="Huge"><a href="' + hugeUrl + '">Link</a>',
        "received",
        { remoteImages: true },
      );
      const redosMs = performance.now() - redosT0;
      const imgSpaceInfo = {
        onSrcs: [...imgOnHost.querySelectorAll("img")].map((el) => el.getAttribute("src")),
        onWidths: [...imgOnHost.querySelectorAll("img")].map((el) => el.naturalWidth),
        onBlocked: imgOnRep.blockedRemoteImages,
        onUnsupported: imgOnRep.unsupportedImages,
        offImgs: imgOffHost.querySelectorAll("img").length,
        offHolds: imgOffHost.querySelectorAll(".mail-image-hold").length,
        offBlocked: imgOffRep.blockedRemoteImages,
        offUnsupported: imgOffRep.unsupportedImages,
        sendImgs: imgSendHost.querySelectorAll("img").length,
        sendBlocked: imgSendRep.blockedRemoteImages,
        sendUnsupported: imgSendRep.unsupportedImages,
        badImgs: imgBadHost.querySelectorAll("img").length,
        badBlocked: imgBadRep.blockedRemoteImages,
        badUnsupported: imgBadRep.unsupportedImages,
        redosHref: hugeHref,
        redosImgs: imgRedosHost.querySelectorAll("img").length,
        redosLinks: imgRedosHost.querySelectorAll("a").length,
        redosBlocked: imgRedosRep.blockedRemoteImages,
        redosUnsupported: imgRedosRep.unsupportedImages,
        redosFast: redosMs < 500,
      };

      // PERF-W3 in real Chromium: 2,500-row / 300-rule giant received mail stays fast and sets formattingLimited,
      // while normal commercial HTML mail keeps all styles with formattingLimited=false and zero querySelectorAll on 2-part selectors.
      const p3GiantRules = [];
      for (let i = 0; i < 300; i++) {
        if (i % 4 === 0) p3GiantRules.push(".row td { color: rgb(34, 51, 68); padding: 4px 8px; font-size: 13px; }");
        else if (i % 4 === 1) p3GiantRules.push(".tbl .cell { background-color: rgb(250, 250, 250); border-bottom: 1px solid rgb(238, 238, 238); }");
        else if (i % 4 === 2) p3GiantRules.push(".row .lbl { font-weight: 600; color: rgb(17, 34, 51); }");
        else p3GiantRules.push(".unused-" + i + " td { color: rgb(153, 153, 153); }");
      }
      const p3GiantRows = '<tr class="row"><td class="cell"><span class="lbl">Item</span></td><td class="cell">Desc</td><td class="cell">$12.34</td></tr>'.repeat(2500);
      const p3GiantHtml = "<style>" + p3GiantRules.join("\\n") + "</style><table class='tbl'><tbody>" + p3GiantRows + "</tbody></table><script>window.__p3Xss=1</script>";
      const p3GiantHost = document.createElement("div");
      p3GiantHost.className = "body is-html";
      const p3T0 = performance.now();
      const p3GiantRep = window.morrowMailSanitizer.append(p3GiantHost, p3GiantHtml, "received");
      const p3GiantMs = Math.round((performance.now() - p3T0) * 100) / 100;

      const p3NormRules = [];
      for (let i = 0; i < 120; i++) p3NormRules.push(".c" + (i % 30) + " td { color: rgb(31, 41, 55); padding: 6px 10px; }");
      const p3NormRows = [];
      for (let r = 0; r < 60; r++) p3NormRows.push('<tr class="c' + (r % 30) + '"><td style="font-size:14px"><span class="badge">R' + r + '</span></td><td>$10</td></tr>');
      const p3NormHost = document.createElement("div");
      p3NormHost.className = "body is-html";
      let p3NormQsa = 0;
      const p3OrigQsa = p3NormHost.querySelectorAll.bind(p3NormHost);
      p3NormHost.querySelectorAll = (sel) => { p3NormQsa += 1; return p3OrigQsa(sel); };
      const p3NormRep = window.morrowMailSanitizer.append(
        p3NormHost,
        "<style>" + p3NormRules.join("\\n") + "\\n.main .badge { font-weight: 700; }</style><table class='main'><tbody>" + p3NormRows.join("") + "</tbody></table>",
        "received",
      );
      const perfW3Info = {
        giantMs: p3GiantMs,
        giantLimited: p3GiantRep.formattingLimited,
        giantRows: p3GiantHost.querySelectorAll("tr").length,
        giantFirstTdColor: p3GiantHost.querySelector("td")?.style.getPropertyValue("color") || "",
        giantScripts: p3GiantHost.querySelectorAll("script").length,
        normLimited: p3NormRep.formattingLimited,
        normQsa: p3NormQsa,
        normTdColor: p3OrigQsa("td")[0]?.style.getPropertyValue("color") || "",
        normTdFontSize: p3OrigQsa("td")[0]?.style.getPropertyValue("font-size") || "",
        normBadgeWeight: p3OrigQsa(".mmail-badge")[0]?.style.getPropertyValue("font-weight") || "",
      };

      // Bug 6 in real Chromium layout: images not wrapped in .reader-direct-prose and keep 820px width
      const imgs = [...document.querySelectorAll("#reader .body img")];
      const imgWidths = imgs.map(img => Math.round(img.getBoundingClientRect().width));
      const imgInDirectProse = imgs.some(img => !!img.closest(".reader-direct-prose"));
      const linkedAInDirectProse = !!document.querySelector("#reader .body a[href*='promo']")?.closest(".reader-direct-prose");
      const proseWidths = [...document.querySelectorAll("#reader .body .reader-direct-prose")].map(el => Math.round(el.getBoundingClientRect().width));

      // Bug 4b in real Chromium [data-mail-layout="window"]
      document.getElementById("shell").setAttribute("data-mail-layout", "window");
      const hiddenPane = document.createElement("div");
      hiddenPane.className = "body is-html";
      window.morrowMailSanitizer.append(
        hiddenPane,
        '<blockquote>Window layout quote</blockquote><blockquote style="display:none">Hidden quote</blockquote>',
        "received",
      );
      document.getElementById("reader").appendChild(hiddenPane);
      window.morrowReaderQuoteFold.mount(hiddenPane, null);
      const winLayoutDetailsCount = hiddenPane.querySelectorAll("details.reader-quote-fold").length;
      const winLayoutQuoteCount = hiddenPane.querySelectorAll("blockquote.reader-quote-block").length;
      const winLayoutQuoteDepth = hiddenPane.querySelector("blockquote.reader-quote-block")?.dataset.quoteDepth || "";
      const winLayoutQuoteText = hiddenPane.querySelector("blockquote.reader-quote-block")?.textContent || "";
      document.getElementById("shell").setAttribute("data-mail-layout", "bottom");
      hiddenPane.remove();

      // Bug 4a in real Chromium on plain email
      await openMessage("m-plain", true);
      await new Promise(r => setTimeout(r, 60));
      const plainEmptyPs = [...document.querySelectorAll("#reader .body p")].filter(p => p.textContent === "").length;
      const plainDetailsCount = document.querySelectorAll("#reader .body details.reader-quote-fold").length;
      const plainQuoteNodes = [...document.querySelectorAll("#reader .body blockquote.reader-quote-block")];
      const plainQuotes = plainQuoteNodes.length;
      const plainQuoteTexts = plainQuoteNodes.map(q => q.textContent);
      const plainLightBar = plainQuoteNodes[0] ? getComputedStyle(plainQuoteNodes[0]).borderLeftColor : "";
      document.documentElement.setAttribute("data-theme", "dark");
      const plainDarkBar = plainQuoteNodes[0] ? getComputedStyle(plainQuoteNodes[0]).borderLeftColor : "";
      document.documentElement.setAttribute("data-theme", "light");

      // Bug 4c in real Chromium: 4-level enterprise HTML blockquote stays expanded, indented <= 64px, searchable & link-listed
      await openMessage("m-nested-html", true);
      await new Promise(r => setTimeout(r, 60));
      const htmlBodyEl = document.querySelector("#reader .body.is-html");
      const nestedHtmlDetailsCount = htmlBodyEl.querySelectorAll("details.reader-quote-fold").length;
      const nestedHtmlBlocks = [...htmlBodyEl.querySelectorAll("blockquote.reader-quote-block")];
      const nestedHtmlDepths = nestedHtmlBlocks.map(q => q.dataset.quoteDepth);
      const l4Block = nestedHtmlBlocks[3];
      const l4Rect = l4Block ? l4Block.querySelector("p")?.getBoundingClientRect() : null;
      const bodyContentLeft = htmlBodyEl.getBoundingClientRect().left + parseFloat(getComputedStyle(htmlBodyEl).paddingLeft || "0");
      const l4Height = l4Rect ? Math.round(l4Rect.height) : 0;
      const l4Indent = l4Rect ? Math.round(l4Rect.left - bodyContentLeft) : 999;
      const htmlLightBars = nestedHtmlBlocks.map(q => getComputedStyle(q).borderLeftColor);
      document.documentElement.setAttribute("data-theme", "dark");
      const htmlDarkBars = nestedHtmlBlocks.map(q => getComputedStyle(q).borderLeftColor);
      document.documentElement.setAttribute("data-theme", "light");

      // reader-links & reader-find directly hit level-4 content
      document.querySelector("#reader .reader-links-trigger")?.click();
      const nestedLinks = [...document.querySelectorAll("#reader-links-dialog li code")].map(n => n.textContent);
      document.querySelector("#reader-links-dialog header button")?.click();
      await new Promise(r => setTimeout(r, 20));
      const findTrigger = [...document.querySelectorAll("#reader button")].find(b => b.textContent === "Find in this email");
      findTrigger?.click();
      const findForm = document.querySelector("#reader form.reader-find");
      const findInput = findForm?.querySelector("input");
      if (findInput) {
        findInput.value = "Enterprise Level 4 Body";
        findInput.dispatchEvent(new Event("input", { bubbles: true }));
        findForm.dispatchEvent(new Event("submit", { cancelable: true }));
      }
      const nestedFindStatus = findForm?.querySelector('[role="status"]')?.textContent || "";
      findForm?.querySelectorAll("button")[2]?.click();

      // Bug 4d in real Chromium: multi-level plain text >, >>, >>> continuous nesting & > >100ms guard
      await openMessage("m-nested-plain", true);
      await new Promise(r => setTimeout(r, 60));
      const nestedPlainOuter = [...document.querySelectorAll("#reader .body.is-plain > blockquote.reader-quote-block")];
      const nestedPlainOuterCount = nestedPlainOuter.length;
      const nestedPlainFirstChildren = nestedPlainOuter[0]
        ? [...nestedPlainOuter[0].children].map(el => el.tagName + ":" + (el.dataset?.quoteDepth || "") + ":" + el.textContent)
        : [];
      const nestedPlainGuardText = nestedPlainOuter[1]?.textContent || "";
      const nestedPlainGuardNestedCount = nestedPlainOuter[1]?.querySelectorAll("blockquote").length ?? -1;
      document.documentElement.setAttribute("data-theme", "dark");
      const nestedPlainDarkBars = [
        nestedPlainOuter[0],
        nestedPlainOuter[0]?.querySelector('blockquote[data-quote-depth="2"]'),
        nestedPlainOuter[0]?.querySelector('blockquote[data-quote-depth="3"]'),
      ].map(el => (el ? getComputedStyle(el).borderLeftColor : ""));
      document.documentElement.setAttribute("data-theme", "light");

      // Bug 7 in real Chromium
      const h = window.morrowReaderNavigation.history();
      const e1 = { accountId: "a", id: "1" }, e2 = { accountId: "a", id: "2" }, e3 = { accountId: "a", id: "3" };
      h.record(e1); h.record(e2); h.record(e3); h.arrive(e2); h.remove(e2);
      const navAfterRemoveMid = { cur: h.current()?.id || null, back: h.target(-1)?.id || null, fwd: h.target(1)?.id || null };

      // Bug 8 in real Chromium
      const dp = document.getElementById("attachment-preview-data");
      const st = document.getElementById("attachment-preview-status");
      window.morrowAttachmentDataPreview.render({ type: "csv", columns: 1, total: 1, rows: [["R1"]] }, st);
      window.morrowAttachmentDataPreview.render({ type: "csv", columns: 1, total: 1, rows: [["R2"]] }, null);
      const tableCountAfterTwice = dp.querySelectorAll("table").length;
      const tableCell = dp.querySelector("tbody td")?.textContent || "";
      window.morrowAttachmentDataPreview.clear();

      // R14 T3: Dark/Light + HighContrast 5-level quote bars keep distinct palette
      await openMessage("m-five-quote", true);
      await new Promise(r => setTimeout(r, 60));
      const contrastBtn = document.querySelector("#reader .reader-contrast");
      if (contrastBtn && contrastBtn.getAttribute("aria-pressed") !== "true") contrastBtn.click();
      await new Promise(r => setTimeout(r, 30));
      const fiveBody = document.querySelector("#reader .body.is-html");
      const fiveBlocks = [...fiveBody.querySelectorAll("blockquote.reader-quote-block")];
      const hcLightBg = getComputedStyle(fiveBody).backgroundColor;
      const hcLightBars = fiveBlocks.map(q => getComputedStyle(q).borderLeftColor);
      document.documentElement.setAttribute("data-theme", "dark");
      const hcDarkBg = getComputedStyle(fiveBody).backgroundColor;
      const hcDarkBars = fiveBlocks.map(q => getComputedStyle(q).borderLeftColor);
      if (contrastBtn && contrastBtn.getAttribute("aria-pressed") === "true") contrastBtn.click();
      await new Promise(r => setTimeout(r, 30));
      const offDarkBg = getComputedStyle(fiveBody).backgroundColor;
      const offDarkBars = fiveBlocks.map(q => getComputedStyle(q).borderLeftColor);
      document.documentElement.setAttribute("data-theme", "light");

      // R14 T4: Sender !important override protection & RTL logical border-left cleanup
      await openMessage("m-important-ltr", true);
      await new Promise(r => setTimeout(r, 60));
      const ltrQ = document.querySelector("#reader .body.is-html blockquote.reader-quote-block");
      const ltrStyle = getComputedStyle(ltrQ);
      const ltrMetrics = {
        borderLeftWidth: ltrStyle.borderLeftWidth,
        borderLeftColor: ltrStyle.borderLeftColor,
        borderRightWidth: ltrStyle.borderRightWidth,
        borderTopWidth: ltrStyle.borderTopWidth,
        borderBottomWidth: ltrStyle.borderBottomWidth,
        marginLeft: ltrStyle.marginLeft,
        paddingLeft: ltrStyle.paddingLeft,
        paddingRight: ltrStyle.paddingRight,
        borderTopLeftRadius: ltrStyle.borderTopLeftRadius,
      };

      await openMessage("m-important-rtl", true);
      await new Promise(r => setTimeout(r, 60));
      const rtlQ = document.querySelector("#reader .body.is-html blockquote.reader-quote-block");
      const rtlStyle = getComputedStyle(rtlQ);
      const rtlMetrics = {
        direction: rtlStyle.direction,
        borderRightWidth: rtlStyle.borderRightWidth,
        borderRightColor: rtlStyle.borderRightColor,
        borderLeftWidth: rtlStyle.borderLeftWidth,
        marginLeft: rtlStyle.marginLeft,
        marginRight: rtlStyle.marginRight,
        paddingRight: rtlStyle.paddingRight,
        paddingLeft: rtlStyle.paddingLeft,
      };

      return {
        firstOpen, openStateAfterDismiss, domCountAfterClose, secondOpen,
        bgComputed, scInfo, imgSpaceInfo, perfW3Info,
        imgWidths, imgInDirectProse, linkedAInDirectProse, proseWidths,
        winLayoutDetailsCount, winLayoutQuoteCount, winLayoutQuoteDepth, winLayoutQuoteText,
        plainEmptyPs, plainDetailsCount, plainQuotes, plainQuoteTexts, plainLightBar, plainDarkBar,
        nestedHtmlDetailsCount, nestedHtmlDepths, l4Height, l4Indent, htmlLightBars, htmlDarkBars,
        nestedLinks, nestedFindStatus,
        nestedPlainOuterCount, nestedPlainFirstChildren, nestedPlainGuardText, nestedPlainGuardNestedCount, nestedPlainDarkBars,
        navAfterRemoveMid,
        tableCountAfterTwice, tableCell,
        hcLightBg, hcLightBars, hcDarkBg, hcDarkBars, offDarkBg, offDarkBars,
        ltrMetrics, rtlMetrics,
      };
    })()`);

    assert.equal(mainRes.firstOpen, true);
    assert.equal(mainRes.openStateAfterDismiss, false);
    assert.equal(mainRes.domCountAfterClose, 0);
    assert.equal(mainRes.secondOpen, true);
    assert.match(mainRes.bgComputed, /linear-gradient/);
    assert.deepEqual(mainRes.scInfo, {
      cls: "mmail-card",
      id: "mmail-p",
      color: "rgb(12, 34, 56)",
      bg: "rgb(200, 210, 220)",
    });
    assert.deepEqual(mainRes.imgSpaceInfo, {
      onSrcs: [
        `${baseUrl}/__fixture/Quarter%204.png`,
        `${baseUrl}/__fixture/Quarter%204.png`,
      ],
      onWidths: [1, 1],
      onBlocked: 0,
      onUnsupported: 0,
      offImgs: 0,
      offHolds: 1,
      offBlocked: 1,
      offUnsupported: 0,
      sendImgs: 0,
      sendBlocked: 1,
      sendUnsupported: 0,
      badImgs: 0,
      badBlocked: 0,
      badUnsupported: 2,
      redosHref: "",
      redosImgs: 0,
      redosLinks: 0,
      redosBlocked: 0,
      redosUnsupported: 1,
      redosFast: true,
    });
    assert.equal(mainRes.perfW3Info.giantLimited, true);
    assert.equal(mainRes.perfW3Info.giantRows, 2500);
    assert.equal(mainRes.perfW3Info.giantFirstTdColor, "rgb(34, 51, 68)");
    assert.equal(mainRes.perfW3Info.giantScripts, 0);
    assert.ok(mainRes.perfW3Info.giantMs < 500, `Expected bounded 2500r/300rules received sanitize (<500ms), took ${mainRes.perfW3Info.giantMs}ms`);
    assert.equal(mainRes.perfW3Info.normLimited, false);
    assert.equal(mainRes.perfW3Info.normQsa, 0);
    assert.equal(mainRes.perfW3Info.normTdColor, "rgb(31, 41, 55)");
    assert.equal(mainRes.perfW3Info.normTdFontSize, "14px");
    assert.equal(mainRes.perfW3Info.normBadgeWeight, "700");
    assert.equal(mainRes.imgInDirectProse, false);
    assert.equal(mainRes.linkedAInDirectProse, false);
    assert.ok(mainRes.imgWidths.length === 2 && mainRes.imgWidths.every((w) => w >= 800), `Expected >=800px images, got ${JSON.stringify(mainRes.imgWidths)}`);
    assert.ok(mainRes.proseWidths.every((w) => w > 0 && w <= 680), `Expected 68ch prose widths <= 680px, got ${JSON.stringify(mainRes.proseWidths)}`);
    assert.equal(mainRes.winLayoutDetailsCount, 0);
    assert.equal(mainRes.winLayoutQuoteCount, 1);
    assert.equal(mainRes.winLayoutQuoteDepth, "1");
    assert.equal(mainRes.winLayoutQuoteText, "Window layout quote");
    assert.equal(mainRes.plainEmptyPs, 0);
    assert.equal(mainRes.plainDetailsCount, 0);
    assert.equal(mainRes.plainQuotes, 2);
    assert.deepEqual(mainRes.plainQuoteTexts, ["Quoted start", "Quoted end"]);
    assert.equal(mainRes.plainLightBar, "rgb(43, 108, 176)");
    assert.equal(mainRes.plainDarkBar, "rgb(99, 164, 235)");
    assert.equal(mainRes.nestedHtmlDetailsCount, 0);
    assert.deepEqual(mainRes.nestedHtmlDepths, ["1", "2", "3", "4"]);
    assert.ok(mainRes.l4Height > 0, `Level 4 enterprise HTML quote must be visible immediately (height=${mainRes.l4Height})`);
    assert.ok(mainRes.l4Indent >= 40 && mainRes.l4Indent <= 64, `Level 4 indent must stay compact <= 64px, got ${mainRes.l4Indent}`);
    assert.deepEqual(mainRes.htmlLightBars, ["rgb(43, 108, 176)", "rgb(44, 122, 91)", "rgb(123, 79, 158)", "rgb(180, 83, 9)"]);
    assert.deepEqual(mainRes.htmlDarkBars, ["rgb(43, 108, 176)", "rgb(44, 122, 91)", "rgb(123, 79, 158)", "rgb(180, 83, 9)"]);
    assert.deepEqual(mainRes.nestedLinks, ["https://example.com/deep-quote"]);
    assert.equal(mainRes.nestedFindStatus, "1 of 1");
    assert.equal(mainRes.nestedPlainOuterCount, 2);
    assert.equal(mainRes.nestedPlainFirstChildren.length, 3);
    assert.equal(mainRes.nestedPlainFirstChildren[0], "P::Level 1");
    assert.match(mainRes.nestedPlainFirstChildren[1], /^BLOCKQUOTE:2:/);
    assert.equal(mainRes.nestedPlainFirstChildren[2], "P::Back to 1");
    assert.equal(mainRes.nestedPlainGuardText, ">100ms");
    assert.equal(mainRes.nestedPlainGuardNestedCount, 0);
    assert.deepEqual(mainRes.nestedPlainDarkBars, ["rgb(99, 164, 235)", "rgb(123, 196, 158)", "rgb(183, 148, 230)"]);
    assert.deepEqual(mainRes.navAfterRemoveMid, { cur: "1", back: null, fwd: "3" });
    assert.equal(mainRes.tableCountAfterTwice, 1);
    assert.equal(mainRes.tableCell, "R2");
    assert.equal(mainRes.hcLightBg, "rgb(255, 255, 255)");
    assert.deepEqual(mainRes.hcLightBars, ["rgb(43, 108, 176)", "rgb(44, 122, 91)", "rgb(123, 79, 158)", "rgb(180, 83, 9)", "rgb(159, 58, 86)"]);
    assert.equal(mainRes.hcDarkBg, "rgb(17, 17, 17)");
    assert.deepEqual(mainRes.hcDarkBars, ["rgb(99, 164, 235)", "rgb(123, 196, 158)", "rgb(183, 148, 230)", "rgb(229, 164, 84)", "rgb(229, 133, 159)"]);
    assert.equal(mainRes.offDarkBg, "rgb(255, 255, 255)");
    assert.deepEqual(mainRes.offDarkBars, ["rgb(43, 108, 176)", "rgb(44, 122, 91)", "rgb(123, 79, 158)", "rgb(180, 83, 9)", "rgb(159, 58, 86)"]);
    assert.deepEqual(mainRes.ltrMetrics, {
      borderLeftWidth: "2px",
      borderLeftColor: "rgb(43, 108, 176)",
      borderRightWidth: "0px",
      borderTopWidth: "0px",
      borderBottomWidth: "0px",
      marginLeft: "0px",
      paddingLeft: "10px",
      paddingRight: "0px",
      borderTopLeftRadius: "0px",
    });
    assert.deepEqual(mainRes.rtlMetrics, {
      direction: "rtl",
      borderRightWidth: "2px",
      borderRightColor: "rgb(43, 108, 176)",
      borderLeftWidth: "0px",
      marginLeft: "0px",
      marginRight: "0px",
      paddingRight: "10px",
      paddingLeft: "0px",
    });

    // Part 2: receipt-pdf-preview.html in live Chromium (Bugs 2 & 3 with real pdf-preview.bundle.js!)
    await cdp("Page.removeScriptToEvaluateOnNewDocument", { identifier: s1.identifier });
    await cdp("Emulation.setDeviceMetricsOverride", { width: 820, height: 520, deviceScaleFactor: 1, mobile: false });
    const shortMultiPagePdf = Array.from(syntheticPdfBytes(32, 595, 140, "Receipt Short Page"));
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `((bytes) => {
        window.receiptPdf = {
          bytes: async () => Uint8Array.from(bytes),
          ready: async () => true,
          save: async () => ({}),
          cancel: async () => {},
        };
      })(${JSON.stringify(shortMultiPagePdf)});`,
    });

    await cdp("Page.navigate", { url: `${baseUrl}/renderer/receipt-pdf-preview.html` });
    await evalPage(`new Promise((resolve, reject) => {
      const deadline = Date.now() + 8000;
      const check = () => {
        const save = document.getElementById("save");
        const ctrl = document.querySelector(".pdf-preview-controls");
        if (save && !save.disabled && ctrl) return resolve(true);
        if (Date.now() > deadline) return reject(new Error("receipt-pdf-preview did not become ready"));
        setTimeout(check, 10);
      };
      check();
    })`);

    // Immediately jump to page 28 while pages 2..27 load in background!
    const jumpCheck = await evalPage(`(async () => {
      const ctrl = document.querySelector(".pdf-preview-controls");
      const forms = [...ctrl.querySelectorAll("form")];
      const stage = document.getElementById("stage");
      const pages = document.getElementById("pages");
      const pageInput = ctrl.querySelector('input[inputmode="numeric"]');
      const goBtn = ctrl.querySelector('button[aria-label="Go to PDF page"]');
      const searchInput = ctrl.querySelector('input[type="search"]');
      const findBtn = ctrl.querySelector('button[aria-label="Find in PDF"]');

      const ctrlRect = ctrl.getBoundingClientRect();
      const stageRect = stage.getBoundingClientRect();
      const formRects = forms.map(f => f.getBoundingClientRect());
      const goRect = goBtn.getBoundingClientRect();
      const findRect = findBtn.getBoundingClientRect();
      const goHit = document.elementFromPoint(goRect.left + goRect.width / 2, goRect.top + goRect.height / 2);
      const findHit = document.elementFromPoint(findRect.left + findRect.width / 2, findRect.top + findRect.height / 2);

      pageInput.value = "28";
      goBtn.click();

      // Wait until all 32 slots are created + painted
      await new Promise((resolve, reject) => {
        const deadline = Date.now() + 8000;
        const waitAll = () => {
          if (pages.children.length === 32 && Number(pageInput.value) === 28 && stage.scrollTop > 1000) return resolve();
          if (Date.now() > deadline) return resolve(); // inspect final state below
          setTimeout(waitAll, 20);
        };
        setTimeout(waitAll, 150);
      });
      await new Promise(r => setTimeout(r, 120));

      const slot28 = pages.children[27];
      return {
        stagePosition: getComputedStyle(stage).position,
        ctrlHeight: Math.round(ctrlRect.height),
        ctrlBottom: Math.round(ctrlRect.bottom),
        stageTop: Math.round(stageRect.top),
        formHeights: formRects.map(r => Math.round(r.height)),
        goHitIsBtn: goHit === goBtn || goBtn.contains(goHit),
        findHitIsBtn: findHit === findBtn || findBtn.contains(findHit),
        totalSlots: pages.children.length,
        finalPageInput: pageInput.value,
        scrollTop: Math.round(stage.scrollTop),
        slot28OffsetTop: slot28 ? Math.round(slot28.offsetTop) : -1,
        maxScroll: Math.round(stage.scrollHeight - stage.clientHeight),
      };
    })()`);

    assert.equal(jumpCheck.stagePosition, "relative");
    assert.ok(jumpCheck.ctrlHeight >= 32, `toolbar collapsed: height=${jumpCheck.ctrlHeight}`);
    assert.ok(jumpCheck.ctrlBottom <= jumpCheck.stageTop + 1, `toolbar overlaps stage: ${jumpCheck.ctrlBottom} > ${jumpCheck.stageTop}`);
    assert.ok(jumpCheck.formHeights.every((h) => h >= 32), `forms collapsed: ${JSON.stringify(jumpCheck.formHeights)}`);
    assert.equal(jumpCheck.goHitIsBtn, true, "Go button must receive pointer hit-test (not covered by #stage)");
    assert.equal(jumpCheck.findHitIsBtn, true, "Find button must receive pointer hit-test (not covered by #stage)");
    assert.equal(jumpCheck.totalSlots, 32);
    assert.equal(jumpCheck.finalPageInput, "28", `pageInput drifted after background page insertion: ${jumpCheck.finalPageInput}`);
    const expectedScroll = Math.min(jumpCheck.slot28OffsetTop, jumpCheck.maxScroll);
    assert.ok(
      Math.abs(jumpCheck.scrollTop - expectedScroll) <= 4,
      `scrollTop drifted from page 28: scrollTop=${jumpCheck.scrollTop}, expected=${expectedScroll}`,
    );

    assert.deepEqual(errors, [], `Unexpected Chromium console/runtime errors: ${errors.join("; ")}`);
    console.log("cdp-r12-w1-reader-preview-fixes-ok");
  } finally {
    await cleanup();
  }
}

async function main() {
  if (process.argv.includes("--cdp")) {
    await runOfflineTests();
    await runCdpTests();
  } else {
    await runOfflineTests();
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
