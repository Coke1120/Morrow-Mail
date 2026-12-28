#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function createStrictHighlightPolyfill(win) {
  const map = new Map();
  class StrictHighlight extends Set {
    constructor(...ranges) {
      super();
      for (const r of ranges) this.add(r);
    }
    add(range) {
      if (!range || typeof range !== "object" || !("startContainer" in range)) {
        throw new TypeError("Failed to execute 'add' on 'Highlight': parameter 1 is not of type 'AbstractRange'.");
      }
      return super.add(range);
    }
  }
  win.Highlight = StrictHighlight;
  win.CSS = win.CSS || {};
  win.CSS.highlights = map;
  return map;
}

function makeManualRaf(win) {
  let nextId = 1;
  const queue = new Map();
  win.requestAnimationFrame = fn => {
    const id = nextId++;
    queue.set(id, fn);
    return id;
  };
  win.cancelAnimationFrame = id => {
    queue.delete(id);
  };
  return {
    pending: () => queue.size,
    flush() {
      const entries = [...queue.entries()];
      queue.clear();
      for (const [, fn] of entries) fn(0);
    },
  };
}

async function testComposeFindRestoresReplyQuoteStyles() {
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
    createStrictHighlightPolyfill(window);
    makeManualRaf(window);

    const editor = document.getElementById("compose-editor");
    editor.getBoundingClientRect = () => ({ top: 0, bottom: 500, left: 0, right: 500, width: 500, height: 500 });
    window.Range.prototype.getBoundingClientRect = () => ({ top: 10, bottom: 20, left: 0, right: 50, width: 50, height: 10 });
    editor.innerHTML = `<p>alpha draft</p>`
      + `<div data-compose-reply-quote="1" style="margin-top: 1em; border-left: 2px solid rgb(131, 147, 139);">`
      + `<p style="color: rgb(25, 60, 52); margin: 12px 0;">quoted alpha</p>`
      + `<span style="" data-mail-style="color: rgb(255, 0, 0);">cleared-quote-span</span>`
      + `</div>`;

    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/mail-html-sanitizer.js"), "utf8"), ctx);
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/compose-format.js"), "utf8"), ctx);
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/compose-find.js"), "utf8"), ctx);

    document.execCommand = (cmd, _ui, html) => {
      if (cmd === "insertHTML") {
        editor.innerHTML = html;
      }
      return true;
    };

    let capturedOnSync = "";
    window.morrowComposeFind.mount({
      dialog: document.getElementById("compose"),
      editor,
      available: () => true,
      sync: () => {
        capturedOnSync = window.morrowComposeFormat.capture(editor);
      },
    });

    document.getElementById("compose-find-open").click();
    const query = document.getElementById("compose-find-query");
    query.value = "alpha";
    query.dispatchEvent(new window.Event("input", { bubbles: true }));
    document.getElementById("compose-find-replacement").value = "ALPHA";
    document.getElementById("compose-find-replace-next").click();

    const quote = editor.querySelector("[data-compose-reply-quote]");
    const quotedP = quote.querySelector("p");
    const clearedSpan = quote.querySelector("span");

    assert.ok(quote.hasAttribute("style"), "compose-find must restore inline style on [data-compose-reply-quote]");
    assert.equal(quote.style.marginTop, "1em");
    assert.ok(quotedP.hasAttribute("style"), "compose-find must restore inline style on descendants inside [data-compose-reply-quote]");
    assert.equal(quotedP.style.color, "rgb(25, 60, 52)");
    assert.equal(clearedSpan.style.color, "", "stale data-mail-style on empty-style quote span must not resurrect");
    assert.match(capturedOnSync, /color:\s*rgb\(25,\s*60,\s*52\)/i, "captured draft HTML must retain quoted inline style");
  } finally {
    dom.window.close();
  }
}

async function testComposeSelectionFormatRestoresReplyQuoteStyles() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <dialog id="compose" open>
      <div id="compose-bar">
        <button type="button" id="compose-link-open">Link</button>
        <button type="button" id="compose-clear-format">Clear</button>
      </div>
      <div id="compose-editor" contenteditable="true"></div>
    </dialog>
    <dialog id="compose-link">
      <form id="compose-link-form">
        <input id="compose-link-label" />
        <input id="compose-link-address" />
        <p id="compose-link-error"></p>
        <button type="button" id="compose-link-remove">Remove</button>
        <button type="button" id="compose-link-cancel">Cancel</button>
      </form>
    </dialog>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });

  try {
    const { window } = dom;
    const { document } = window;
    const editor = document.getElementById("compose-editor");
    editor.innerHTML = `<p><span style="color: rgb(0, 0, 255);">styled text</span></p>`
      + `<div data-compose-reply-quote="1" style="border-left: 2px solid rgb(131, 147, 139);">`
      + `<p style="color: rgb(25, 60, 52);">quoted body</p>`
      + `</div>`;

    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/mail-html-sanitizer.js"), "utf8"), ctx);
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/compose-format.js"), "utf8"), ctx);
    vm.runInContext(fs.readFileSync(path.join(root, "renderer/compose-selection-format.js"), "utf8"), ctx);

    let insertHtmlCalls = 0;
    document.execCommand = (cmd, _ui, html) => {
      if (cmd === "insertHTML") {
        insertHtmlCalls += 1;
        editor.innerHTML = html;
      }
      return true;
    };

    const notices = [];
    window.morrowComposeSelectionFormat.mount({
      compose: document.getElementById("compose"),
      editor,
      bar: document.getElementById("compose-bar"),
      available: () => true,
      session: () => 1,
      notify: msg => notices.push(msg),
    });

    editor.focus();
    const textNode = editor.querySelector("p span").firstChild;
    const range = document.createRange();
    range.setStart(textNode, 0);
    range.setEnd(textNode, textNode.length);
    const sel = document.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);

    document.getElementById("compose-clear-format").click();

    assert.equal(insertHtmlCalls, 1, `expected insertHTML to run (notices: ${JSON.stringify(notices)})`);
    const quote = editor.querySelector("[data-compose-reply-quote]");
    const quotedP = quote.querySelector("p");
    assert.ok(quote.hasAttribute("style"), "compose-selection-format must restore inline style on [data-compose-reply-quote]");
    assert.ok(quotedP.hasAttribute("style"), "compose-selection-format must restore inline style on quoted descendants");
    assert.equal(quotedP.style.color, "rgb(25, 60, 52)");
    const captured = window.morrowComposeFormat.capture(editor);
    assert.match(captured, /color:\s*rgb\(25,\s*60,\s*52\)/i, "captured draft HTML after clear-format must retain quoted inline style");
  } finally {
    dom.window.close();
  }
}

async function testReaderFindNullRangeGuard() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <article id="pane">
      <div id="controls"></div>
      <div id="body"><p>needle one</p><p>needle two</p></div>
    </article>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });

  try {
    const { window } = dom;
    const { document } = window;
    createStrictHighlightPolyfill(window);
    const src = fs.readFileSync(path.join(root, "renderer/reader-find.js"), "utf8")
      .replace(
        "window.morrowReaderFind = { mount, clear };",
        "window.morrowReaderFind = { mount, clear, __rangeAt: rangeAt, __textIndex: textIndex };",
      );
    vm.runInContext(src, dom.getInternalVMContext(), { filename: "reader-find.js" });

    const body = document.getElementById("body");
    const idx = window.morrowReaderFind.__textIndex(body);
    assert.equal(window.morrowReaderFind.__rangeAt(idx, idx.text.length + 10, 4), null, "rangeAt past end must return null");
    assert.equal(window.morrowReaderFind.__rangeAt({ doc: document, parts: [], text: "", asciiLower: "" }, 0, 1), null, "rangeAt on empty parts must return null");
    assert.equal(window.morrowReaderFind.__rangeAt(idx, 0, idx.text.length + 5), null, "rangeAt when last part is missing must return null");
  } finally {
    dom.window.close();
  }
}

async function testReaderFindImgStyleFilter() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <article id="pane">
      <div id="controls"></div>
      <div id="body"><p>needle one</p><img id="hero" src="cid:hero" alt="Hero"><p id="second">needle two</p></div>
    </article>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });

  try {
    const { window } = dom;
    const { document } = window;
    createStrictHighlightPolyfill(window);
    const raf = makeManualRaf(window);
    window.HTMLElement.prototype.scrollIntoView = () => {};
    window.HTMLElement.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
    window.Range.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
    window.Range.prototype.getBoundingClientRect = () => ({ top: 0, bottom: 20, height: 20 });

    let computedStyleCalls = 0;
    const realGetComputedStyle = window.getComputedStyle.bind(window);
    window.getComputedStyle = el => {
      computedStyleCalls += 1;
      return realGetComputedStyle(el);
    };

    vm.runInContext(fs.readFileSync(path.join(root, "renderer/reader-find.js"), "utf8"), dom.getInternalVMContext(), { filename: "reader-find.js" });

    const pane = document.getElementById("pane");
    const controls = document.getElementById("controls");
    const body = document.getElementById("body");

    window.morrowReaderFind.mount(pane, controls, body, () => true);
    controls.querySelector("button").click();
    const form = pane.querySelector("form.reader-find");
    const input = form.querySelector('input[type="search"]');
    const status = form.querySelector('[role="status"]');

    input.value = "needle";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 2");

    // img style mutation (e.g. height: auto on image load) must NOT schedule re-search or rebuild index.
    computedStyleCalls = 0;
    const img = document.getElementById("hero");
    img.style.height = "auto";
    img.style.maxWidth = "100%";
    await new Promise(r => setTimeout(r, 15));
    assert.equal(raf.pending(), 0, "img style mutation must not schedule index invalidation");
    assert.equal(computedStyleCalls, 0, "img style mutation must not trigger getComputedStyle reflow");

    // Real text-affecting mutation (hiding a paragraph) MUST still invalidate and update matches.
    document.getElementById("second").hidden = true;
    await new Promise(r => setTimeout(r, 15));
    assert.equal(raf.pending(), 1, "hiding a text paragraph must schedule index invalidation");
    raf.flush();
    assert.equal(status.textContent, "1 of 1");

    window.morrowReaderFind.clear();
  } finally {
    dom.window.close();
  }
}

async function testReaderFindPaintSkipsNullRange() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <article id="pane">
      <div id="controls"></div>
      <div id="body"><p>alpha</p><p>beta</p></div>
    </article>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });

  try {
    const { window } = dom;
    const { document } = window;
    const highlights = createStrictHighlightPolyfill(window);
    const raf = makeManualRaf(window);
    window.HTMLElement.prototype.scrollIntoView = () => {};
    window.HTMLElement.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
    window.Range.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
    window.Range.prototype.getBoundingClientRect = () => ({ top: 0, bottom: 20, height: 20 });

    // Force a separator-aligned and out-of-bounds match offset before both group.add() and active highlight.
    const src = fs.readFileSync(path.join(root, "renderer/reader-find.js"), "utf8")
      .replace(
        "if (paintedFrom < 0 || selected < paintedFrom || selected >= paintedFrom + PAINTED_MATCHES) {",
        "if (offsets.length) offsets = [{ start: 5, length: 1 }, { start: 999, length: 3 }]; if (paintedFrom < 0 || selected < paintedFrom || selected >= paintedFrom + PAINTED_MATCHES) {",
      );
    vm.runInContext(src, dom.getInternalVMContext(), { filename: "reader-find.js" });

    const pane = document.getElementById("pane");
    const controls = document.getElementById("controls");
    const body = document.getElementById("body");
    window.morrowReaderFind.mount(pane, controls, body, () => true);
    controls.querySelector("button").click();

    const input = pane.querySelector('form.reader-find input[type="search"]');
    input.value = "alpha";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    // Must not throw TypeError from Highlight.add(null) / new Highlight(null) / reveal(root, null).
    assert.doesNotThrow(() => raf.flush());
    assert.equal(highlights.has("reader-find-current"), false, "null active range must not register active highlight");
    window.morrowReaderFind.clear();
  } finally {
    dom.window.close();
  }
}


async function testReaderQuoteFoldAndFindAutoReveal() {
  const dom = new JSDOM(`<!doctype html><html><body>
    <article id="reader">
      <div class="reader-actions" style="height:44px"></div>
      <div id="controls"></div>
      <div id="body" class="body is-html"></div>
    </article>
  </body></html>`, { url: "https://fixture.invalid", runScripts: "outside-only", pretendToBeVisual: true });

  try {
    const { window } = dom;
    const { document } = window;
    const highlights = createStrictHighlightPolyfill(window);
    const raf = makeManualRaf(window);
    const reader = document.getElementById("reader");
    const actions = reader.querySelector(".reader-actions");
    const controls = document.getElementById("controls");
    const body = document.getElementById("body");

    reader.scrollTop = 0;
    reader.getBoundingClientRect = () => ({ top: 0, bottom: 320, height: 320 });
    actions.getBoundingClientRect = () => ({ top: 0, bottom: 44, height: 44 });
    window.HTMLElement.prototype.scrollIntoView = () => {};
    window.HTMLElement.prototype.getClientRects = () => [{ top: 0, bottom: 20, height: 20 }];
    window.Range.prototype.getClientRects = () => [{ top: 260, bottom: 280, height: 20 }];
    window.Range.prototype.getBoundingClientRect = () => ({ top: 260, bottom: 280, height: 20 });

    const quoteFoldSrc = fs.readFileSync(path.join(root, "renderer/reader-quote-fold.js"), "utf8");
    const readerFindSrc = fs.readFileSync(path.join(root, "renderer/reader-find.js"), "utf8");
    vm.runInContext(quoteFoldSrc, dom.getInternalVMContext(), { filename: "reader-quote-fold.js" });
    vm.runInContext(readerFindSrc, dom.getInternalVMContext(), { filename: "reader-find.js" });

    // 1. Short inline quote (<12 lines), signature, and code-only quote stay open (0 toggles)
    body.innerHTML =
      "<p>Short reply</p>" +
      "<blockquote><p>Line 1</p><p>Line 2</p><p>Line 3</p></blockquote>" +
      "<p>Inline comment</p>" +
      "<blockquote><pre><code>" + Array.from({ length: 16 }, (_, i) => "const x" + i + " = " + i + ";").join("\n") + "</code></pre></blockquote>" +
      "<p>-- \nAlice</p>";
    window.morrowReaderQuoteFold.mount(body, null);
    assert.equal(body.querySelectorAll("[data-quote-toggle]").length, 0, "short inline quote, code-only quote, and signature stay expanded");

    // 2. Long trailing HTML quote (>=12 lines) folds behind Show quoted history (N lines) & toggles via click/Enter/Space
    let deepNested = "<p>Round 20: Clause 14.3 indemnity cap</p>";
    for (let i = 19; i >= 1; i--) {
      deepNested = `<p>Round ${i}: review note</p><blockquote>${deepNested}</blockquote>`;
    }
    body.innerHTML =
      "<p>Latest legal reply.</p>" +
      "<blockquote><p>Short inline quote stays open</p></blockquote>" +
      "<p>Follow-up comment after short quote.</p>" +
      `<blockquote>${deepNested}</blockquote>`;
    window.morrowReaderQuoteFold.mount(body, null);

    const toggles = body.querySelectorAll("[data-quote-toggle]");
    assert.equal(toggles.length, 1, "only long trailing quote folds; short inline quote stays open");
    const toggle = toggles[0];
    const panel = body.querySelector("[data-quote-panel]");
    assert.equal(toggle.getAttribute("aria-expanded"), "false");
    assert.equal(toggle.getAttribute("aria-controls"), panel.id);
    assert.equal(toggle.textContent, "Show quoted history (20 lines)");
    assert.equal(panel.hidden, true);
    assert.equal(body.querySelector("blockquote.reader-quote-block").closest("[hidden]"), null, "short inline quote remains visible");

    // Click expands and collapses
    toggle.click();
    assert.equal(toggle.getAttribute("aria-expanded"), "true");
    assert.equal(toggle.textContent, "Hide quoted history");
    assert.equal(panel.hidden, false);
    toggle.click();
    assert.equal(toggle.getAttribute("aria-expanded"), "false");
    assert.equal(panel.hidden, true);

    // Enter and Space toggle cleanly
    toggle.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    assert.equal(toggle.getAttribute("aria-expanded"), "true");
    assert.equal(panel.hidden, false);
    toggle.dispatchEvent(new window.KeyboardEvent("keydown", { key: " ", bubbles: true, cancelable: true }));
    assert.equal(toggle.getAttribute("aria-expanded"), "false");
    assert.equal(panel.hidden, true);

    // 3. Find in this email matches inside folded quote, skips toggle UI label, auto-expands, and scrolls below sticky find bar
    window.morrowReaderFind.mount(reader, controls, body, () => true);
    controls.querySelector("button").click();
    const form = reader.querySelector("form.reader-find");
    form.getBoundingClientRect = () => ({ top: 44, bottom: 84, height: 40 });
    const input = form.querySelector('input[type="search"]');
    const status = form.querySelector('[role="status"]');

    // Toggle UI button text itself must not pollute search matches
    input.value = "Show quoted history";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "No matches", "quote toggle button text must not be indexed as email content");
    assert.equal(panel.hidden, true, "no match keeps folded quote collapsed");

    // Match inside folded trailing quote auto-expands and scrolls into view below sticky chrome (44+40=84px)
    input.value = "indemnity cap";
    input.dispatchEvent(new window.Event("input", { bubbles: true }));
    raf.flush();
    assert.equal(status.textContent, "1 of 1");
    assert.equal(panel.hidden, false, "match inside folded quote auto-expands panel");
    assert.equal(toggle.getAttribute("aria-expanded"), "true");
    assert.equal(toggle.textContent, "Hide quoted history");
    assert.equal([...highlights.get("reader-find-current")][0].toString(), "indemnity cap");
    // Sticky chrome = 44 + 40 = 84px -> visible center in [84, 320] is 202; match center = 270 -> scrollTop += 68
    assert.equal(reader.scrollTop, 68, "scrolls revealed match below sticky action + find bar");

    // 4. Plain-text long trailing quote (>=12 lines) also folds while signature stays unquoted & expanded
    window.morrowReaderFind.clear();
    body.className = "body is-plain";
    const plainLines = [
      "Thanks for the draft.",
      "",
      "On Mon, Alice wrote:",
      ...Array.from({ length: 14 }, (_, i) => `> Quoted clause line ${i + 1}`),
      "",
      "-- ",
      "> Not a quote inside signature",
    ];
    const plainText = plainLines.join("\n");
    body.replaceChildren();
    for (const part of plainText.split(/\n\s*\n/).filter(s => s.trim())) {
      const p = document.createElement("p");
      p.textContent = part;
      body.appendChild(p);
    }
    window.morrowReaderQuoteFold.mount(body, plainText);
    const plainToggle = body.querySelector("[data-quote-toggle]");
    assert.ok(plainToggle, "long plain-text trailing quote folds");
    assert.equal(plainToggle.textContent, "Show quoted history (14 lines)");
    assert.equal(plainToggle.getAttribute("aria-expanded"), "false");
    const sigParagraph = Array.from(body.children).at(-1);
    assert.match(sigParagraph.textContent, /Not a quote inside signature/);
    assert.equal(sigParagraph.closest("[hidden]"), null, "signature after trailing quote stays visible and expanded");
  } finally {
    dom.window.close();
  }
}

async function testReaderReducedMotionCssParity() {
  const findCss = fs.readFileSync(path.join(root, "renderer/reader-find.css"), "utf8");
  const quoteCss = fs.readFileSync(path.join(root, "renderer/reader-quote-fold.css"), "utf8");
  assert.match(
    findCss,
    /:root\[data-reduced-motion="1"\]\s+\.reader-find:not\(\[hidden\]\)\s*\{[^}]*animation:\s*none\s*!important;/s,
    'reader-find.css must align :root[data-reduced-motion="1"] with prefers-reduced-motion: reduce',
  );
  assert.match(
    quoteCss,
    /:root\[data-reduced-motion="1"\]\s+\.body\s+\.reader-quote-panel:not\(\[hidden\]\)\s*\{[^}]*animation:\s*none\s*!important;/s,
    'reader-quote-fold.css must disable panel reveal animation under :root[data-reduced-motion="1"]',
  );
  assert.match(
    quoteCss,
    /@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{[\s\S]*?\.reader-quote-panel:not\(\[hidden\]\)\s*\{[^}]*animation:\s*none\s*!important;/,
    "reader-quote-fold.css must disable animations under prefers-reduced-motion: reduce",
  );
}

(async () => {
  await testComposeFindRestoresReplyQuoteStyles();
  await testComposeSelectionFormatRestoresReplyQuoteStyles();
  await testReaderFindNullRangeGuard();
  await testReaderFindImgStyleFilter();
  await testReaderFindPaintSkipsNullRange();
  await testReaderQuoteFoldAndFindAutoReveal();
  await testReaderReducedMotionCssParity();
  console.log("w9-fe-1-compose-reader-find-ok");
})().catch(err => {
  console.error(err);
  process.exit(1);
});
