"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { performance } = require("node:perf_hooks");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");
const sanitizerSrc = fs.readFileSync(path.join(root, "renderer", "mail-html-sanitizer.js"), "utf8");
const tableColsSrc = fs.readFileSync(path.join(root, "renderer", "reader-table-columns.js"), "utf8");

function makeHarness() {
  const dom = new JSDOM('<!doctype html><html><body><main id="reader"></main></body></html>');
  const { window } = dom;
  const ctx = vm.createContext({
    window, document: window.document, URL: window.URL,
    matchMedia: () => ({ matches: false }), console,
  });
  vm.runInContext(sanitizerSrc, ctx);
  vm.runInContext(tableColsSrc, ctx);
  return { dom, window, document: window.document, sanitizer: window.morrowMailSanitizer, tableCols: window.morrowReaderTableColumns };
}

function buildNewsletterHtml() {
  const css = "<style>" + Array.from({ length: 24 }, (_, i) =>
    `.c${i} { color: #223344; padding: 4px 8px; }`).join("\n") +
    "\n.hero-bg { background-image: url('https://cdn.example/css-banner.png'); }</style>";
  const remoteImgs = Array.from({ length: 12 }, (_, i) =>
    `<img src="https://cdn.example/img-${i}.png" alt="Hero ${i}" width="120" height="40">`).join("");
  const filler = "Newsletter digest update for quarterly operations and schedule review. ".repeat(40);
  const layoutTables = Array.from({ length: 40 }, (_, i) =>
    `<table role="presentation" width="600" background="https://cdn.example/table-bg-${i % 2}.png" style="border-collapse:collapse;color:#111">` +
    `<tbody><tr><td style="padding:6px">${filler}</td><td style="padding:6px">${i % 4 === 0 ? remoteImgs : "Summary " + i}</td></tr>` +
    `<tr><td style="padding:4px">${filler}</td><td style="padding:4px">Row 2 · ${i}</td></tr></tbody></table>`
  ).join("\n");
  const dataTable =
    '<table class="data"><thead><tr><th scope="col">Order</th><th scope="col">Hub</th></tr></thead>' +
    '<tbody><tr><td>00142</td><td>North</td></tr><tr><td>00143</td><td>South</td></tr></tbody></table>';
  const html = `<html><head><title>Digest <span style="color:red">Title</span></title>${css}</head>` +
    `<body bgcolor="#ffffff" background="https://cdn.example/body-bg.png" style="margin:0">` +
    `<div class="hero-bg" style="background-image:url('https://cdn.example/inline-bg.png')">` +
    `${layoutTables}${dataTable}</div></body></html>`;
  assert.ok(Buffer.byteLength(html, "utf8") >= 200 * 1024, "fixture must be >= 200 KiB");
  return html;
}

(function run() {
  const h = makeHarness();
  const { window, document, sanitizer, tableCols } = h;
  try {
    // 1. parkStyles fast-path, raw-text scan, and body/style parking parity
    const plain = "<div><p>Hello world without tags or attrs of interest</p></div>";
    assert.equal(sanitizer.parkStyles(plain), plain);
    assert.equal(sanitizer.parkStyles("plain text only"), "plain text only");
    const rawSample = '<BODY STYLE="color:red"><style>p[style="x"]{color:blue}</style><script>var s="<div style=1>";</script><p style="font-weight:700">Hi</p></BODY >';
    assert.equal(
      sanitizer.parkStyles(rawSample),
      '<div data-mail-body="" data-mail-style="color:red"><style>p[style="x"]{color:blue}</style><script>var s="<div style=1>";</script><p data-mail-style="font-weight:700">Hi</p></div>'
    );

    // 2. 200KB newsletter: timing, 0 layout-table forced reflows, 0 second <template> parse, blockedRemoteImageList
    const newsletter = buildNewsletterHtml();
    const reader = document.getElementById("reader");
    const wrapper = document.createElement("div");
    wrapper.className = "body is-html";
    reader.appendChild(wrapper);

    let gcsCalls = 0;
    let rectCalls = 0;
    let templateCreates = 0;
    const origGcs = window.getComputedStyle.bind(window);
    window.getComputedStyle = (el, pseudo) => {
      if (el && el.closest && el.closest("table") && !el.closest("table.mmail-data")) gcsCalls += 1;
      return origGcs(el, pseudo);
    };
    const origRect = window.Element.prototype.getBoundingClientRect;
    window.Element.prototype.getBoundingClientRect = function (...args) {
      if (this.closest && this.closest("table") && !this.closest("table.mmail-data")) rectCalls += 1;
      return origRect.apply(this, args);
    };

    const t0 = performance.now();
    const report = sanitizer.append(wrapper, newsletter, "received", { remoteImages: false });
    const origCreate = document.createElement.bind(document);
    document.createElement = (tag, opts) => {
      if (String(tag).toLowerCase() === "template") templateCreates += 1;
      return origCreate(tag, opts);
    };
    tableCols.mount(wrapper, newsletter, sanitizer.parkStyles);
    const elapsedMs = performance.now() - t0;

    assert.equal(gcsCalls, 0, "layout tables must not trigger getComputedStyle");
    assert.equal(rectCalls, 0, "layout tables must not trigger getBoundingClientRect");

    const details = reader.querySelectorAll("[data-reader-table-columns]");
    assert.equal(details.length, 1, "only the genuine <th> data table mounts controls");
    details[0].open = true;
    details[0].dispatchEvent(new window.Event("toggle"));
    const secondTemplateParses = templateCreates;
    assert.equal(secondTemplateParses, 0, "clean data table must short-circuit sourceCheck with 0 <template> parses");
    assert.ok(details[0].querySelector("button"), "clean data table exposes copy control");

    const blockedSrcs = report.blockedRemoteImageList.map(x => x.src);
    assert.equal(new Set(blockedSrcs).size, blockedSrcs.length, "blockedRemoteImageList must be deduped");
    assert.ok(blockedSrcs.includes("https://cdn.example/img-0.png"), "includes blocked <img>");
    assert.ok(blockedSrcs.includes("https://cdn.example/table-bg-0.png"), "includes blocked layout background");
    assert.ok(blockedSrcs.includes("https://cdn.example/body-bg.png"), "includes blocked body background");
    assert.ok(blockedSrcs.includes("https://cdn.example/css-banner.png"), "includes blocked <style> url()");
    assert.ok(blockedSrcs.includes("https://cdn.example/inline-bg.png"), "includes blocked inline style url()");
    assert.equal(report.blockedRemoteImageList.find(x => x.src === "https://cdn.example/img-0.png").alt, "Hero 0");

    const allowWrap = document.createElement("div");
    const allowRep = sanitizer.append(allowWrap, '<img src="https://cdn.example/ok.png" alt="Ok"><a href="https://cdn.example">Go</a>', "received", { remoteImages: true });
    assert.equal(allowRep.blockedRemoteImageList.length, 0);
    assert.equal(allowWrap.querySelector("img").referrerPolicy, "no-referrer");
    assert.equal(allowWrap.querySelector("a").getAttribute("rel"), "noopener noreferrer");

    // 3. isCleanTable matrix + 0 extra DOM attributes in serialize() + XSS invariants
    const matrixHtml = [
      '<table><thead><tr><th scope="col">A</th><th>B</th></tr></thead><tbody><tr><td>1</td><td>2</td></tr></tbody></table>',
      '<table><thead><tr><th>A</th><th>B</th></tr></thead><tbody><tr><td colspan="25">1</td><td>2</td></tr></tbody></table>',
      '<table><thead><tr><th headers="h1">A</th></tr></thead><tbody><tr><td>1</td></tr></tbody></table>',
      '<table><thead><tr><th scope="row">A</th></tr></thead><tbody><tr><td>1</td></tr></tbody></table>',
      '<div hidden><table><thead><tr><th>A</th></tr></thead><tbody><tr><td>1</td></tr></tbody></table></div>',
      '<table><thead><tr><th><span aria-hidden="true">X</span>A</th></tr></thead><tbody><tr><td>1</td></tr></tbody></table>',
      '<table role="presentation"><thead><tr><th>A</th></tr></thead><tbody><tr><td>1</td></tr></tbody></table>',
    ].join("");
    const mWrap = document.createElement("div");
    sanitizer.append(mWrap, matrixHtml, "received");
    const mTables = Array.from(mWrap.querySelectorAll("table"));
    assert.deepEqual(mTables.map(t => sanitizer.isCleanTable(t)), [true, false, false, false, false, false, false]);

    const serialized = sanitizer.serialize('<table width="400"><tbody><tr><td>Ok</td></tr></tbody></table><script>alert(1)</script><a href="javascript:alert(1)">Bad</a>', "received");
    assert.equal(serialized, '<table width="400"><tbody><tr><td>Ok</td></tr></tbody></table><span>Bad</span>');

    console.log(`check-mail-html-sanitizer-perf: OK (200KB append+mount=${elapsedMs.toFixed(1)}ms, layoutGcs=${gcsCalls}, layoutRects=${rectCalls}, secondTemplateParses=${secondTemplateParses}, blockedUnique=${blockedSrcs.length})`);
  } finally {
    h.dom.window.close();
  }
})();
