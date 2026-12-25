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

(async () => {
  await testComposeFindRestoresReplyQuoteStyles();
  await testComposeSelectionFormatRestoresReplyQuoteStyles();
  await testReaderFindNullRangeGuard();
  await testReaderFindImgStyleFilter();
  await testReaderFindPaintSkipsNullRange();
  console.log("w9-fe-1-compose-reader-find-ok");
})().catch(err => {
  console.error(err);
  process.exit(1);
});
