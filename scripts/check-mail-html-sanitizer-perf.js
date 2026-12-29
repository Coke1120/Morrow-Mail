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


function build250KbNewsletterWithQuotesHtml() {
  const rules = [];
  for (let i = 0; i < 600; i++) {
    const b = i % 30;
    const c = i % 40;
    if (i % 15 === 0) {
      rules.push(`.card-${b} td { color: #${(100 + b).toString(16)}3344; padding: ${(i % 4) + 2}px; font-size: ${12 + (i % 4)}px; }`);
    } else if (i % 15 === 1) {
      rules.push(`table.card-${b} { border-collapse: collapse; width: 100%; background-color: #ffffff; }`);
    } else if (i % 15 === 2) {
      rules.push(`.cell-${b} { color: #223344; padding: 4px 8px; margin: 0; }`);
    } else if (i % 15 === 3) {
      rules.push(`.cell-${b} { color: #112233 !important; padding: 6px 10px !important; }`);
    } else if (i % 15 === 4) {
      rules.push(`blockquote p { color: #555555; margin: 4px 0; padding-left: 8px; }`);
    } else if (i % 15 === 5) {
      rules.push(`.quote-box .q-text { color: #444444; font-size: 13px; border-left: 2px solid #cccccc; }`);
    } else if (i % 15 === 6) {
      rules.push(`.hero-${b} { background-image: url("https://cdn.example/css-hero-${b}.png"); background-color: #f8f9fa; }`);
    } else {
      rules.push(`.c${c} { color: #223344; padding: ${(i % 5) + 1}px; font-size: 14px; }`);
    }
  }
  const css = `<style>\n${rules.join("\n")}\n</style>`;
  const filler = "Quarterly operations newsletter digest and schedule summary for enterprise teams. ".repeat(3);
  const cards = [];
  for (let i = 0; i < 195; i++) {
    const b = i % 30;
    const c = i % 40;
    const img = i % 10 === 0 ? `<img src="https://cdn.example/nl-${i}.png" alt="Banner ${i}" width="120" height="40">` : "";
    cards.push(
      `<table class="card-${b} c${c}" role="presentation" width="600" style="border-collapse:collapse;color:#111;background-color:#fafafa">` +
      `<tbody><tr>` +
      `<td class="cell-${b} c${c} hero-${b}" style="color:#333;padding:8px;font-size:13px;background-color:#fff"><p class="c${(c + 1) % 40}" style="margin:0;color:#222">${filler}</p>${img}</td>` +
      `<td class="cell-${b} c${(c + 2) % 40}" style="padding:6px 12px;color:#000 !important"><span class="c${c}" style="font-size:12px;color:#444">Item ${i} · ${filler}</span></td>` +
      `</tr></tbody></table>`
    );
  }
  const quotes = [];
  for (let q = 0; q < 50; q++) {
    const c = q % 40;
    quotes.push(
      `<blockquote type="cite" class="quote-box c${c}" style="margin:4px 0;padding-left:10px;border-left:2px solid #999">` +
      `<div class="q-meta c${c}" style="color:#666;font-size:12px">On Mon, User ${q} wrote:</div>` +
      `<p class="q-text c${c}" style="color:#333;margin:2px 0;padding-left:4px">${filler}</p>` +
      `<span class="c${c}" style="color:#555;font-size:12px">Reply thread #${q}</span>` +
      `</blockquote>`
    );
  }
  const html = `<html><head><title>Monthly Digest</title>${css}</head>` +
    `<body bgcolor="#ffffff" background="https://cdn.example/body-bg.png" style="margin:0;background-color:#fdfdfd">` +
    `<div class="wrapper c0" style="padding:12px;color:#111">${cards.join("\n")}${quotes.join("\n")}</div></body></html>`;
  assert.ok(Buffer.byteLength(html, "utf8") >= 250 * 1024, "large newsletter fixture must be >= 250 KiB");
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

    // 4. 250KB / 600-rule / 1,500-element newsletter + 50-quote single-flush CSSOM & inert-fragment benchmark
    const largeHtml = build250KbNewsletterWithQuotesHtml();
    const largeWrap = document.createElement("div");
    largeWrap.className = "body is-html";
    reader.appendChild(largeWrap);

    let setPropCalls = 0;
    let rawStyleAttrCalls = 0;
    let liveParentAppends = 0;
    const origSetProp = window.CSSStyleDeclaration.prototype.setProperty;
    const origSetAttr = window.Element.prototype.setAttribute;
    const origLargeAppend = largeWrap.appendChild.bind(largeWrap);
    window.CSSStyleDeclaration.prototype.setProperty = function (...args) {
      setPropCalls += 1;
      return origSetProp.apply(this, args);
    };
    window.Element.prototype.setAttribute = function (name, value) {
      if (String(name).toLowerCase() === "style") rawStyleAttrCalls += 1;
      return origSetAttr.call(this, name, value);
    };
    largeWrap.appendChild = (node) => {
      liveParentAppends += 1;
      return origLargeAppend(node);
    };

    let largeReport;
    let largeMs = 0;
    try {
      const lt0 = performance.now();
      largeReport = sanitizer.append(largeWrap, largeHtml, "received", { remoteImages: false });
      largeMs = performance.now() - lt0;
    } finally {
      window.CSSStyleDeclaration.prototype.setProperty = origSetProp;
      window.Element.prototype.setAttribute = origSetAttr;
      largeWrap.appendChild = origLargeAppend;
    }

    const largeElements = largeWrap.querySelectorAll("*");
    const quoteElements = largeWrap.querySelectorAll("blockquote");
    assert.ok(largeElements.length >= 1500, `expected >= 1500 elements, got ${largeElements.length}`);
    assert.equal(quoteElements.length, 50, "expected 50 blockquotes");
    assert.equal(liveParentAppends, 1, "inert DocumentFragment assembly must attach to live parent exactly once");
    assert.equal(rawStyleAttrCalls, 0, "CSP style-src 'self': sanitizer must never write raw style attributes via setAttribute");
    assert.equal(largeWrap.querySelectorAll("[data-mail-style]").length, 0, "no parked data-mail-style attributes may leak");

    let uniqueWinningDecls = 0;
    for (const el of largeElements) {
      if (el.style.length > 0) uniqueWinningDecls += el.style.length;
    }
    assert.ok(
      setPropCalls <= Math.ceil(uniqueWinningDecls * 1.1),
      `single-flush CSSOM setProperty calls must stay close to final winning declarations (setPropCalls=${setPropCalls}, uniqueWinningDecls=${uniqueWinningDecls})`
    );
    assert.ok(setPropCalls < 10000, `expected single-flush setProperty calls < 10000 (was >30000 pre-opt), got ${setPropCalls}`);
    const largeBlocked = largeReport.blockedRemoteImageList.map((x) => x.src);
    assert.equal(new Set(largeBlocked).size, largeBlocked.length, "large fixture blockedRemoteImageList must be deduped");
    assert.ok(largeBlocked.includes("https://cdn.example/body-bg.png"), "large fixture tracks blocked body background");
    assert.ok(largeBlocked.includes("https://cdn.example/nl-0.png"), "large fixture tracks blocked remote img");
    assert.ok(largeBlocked.some((u) => u.startsWith("https://cdn.example/css-hero-")), "large fixture tracks blocked CSS url()");

    // 5. Cascade semantics parity: 4-pass priority, shorthand/longhand order, invalid fallback recovery, isHtmlRoot, DoS limits
    const cascadeWrap = document.createElement("div");
    cascadeWrap.className = "body is-html";
    let cascadeParentAppends = 0;
    const origCascadeAppend = cascadeWrap.appendChild.bind(cascadeWrap);
    cascadeWrap.appendChild = (node) => {
      cascadeParentAppends += 1;
      return origCascadeAppend(node);
    };
    sanitizer.append(
      cascadeWrap,
      '<style>' +
        'body { background-color: #eeeeee; }' +
        'body p { color: #222222; padding: 10px; }' +
        '.box { color: #111111; padding: 10px; border-color: #aaaaaa; }' +
        '.box { color: #333333 !important; padding: 5px !important; }' +
        '.fb { color: #123456; padding: 10px; }' +
        '.fb { color: not-a-valid-color-token; }' +
      '</style>' +
      '<p class="lead">Root body rule</p>' +
      '<div class="box" style="color:#444444;padding-left:20px;color:#555555 !important">Cascade</div>' +
      '<div class="fb" style="padding-left:20px;padding-left:bogus-length">Fallback</div>',
      "received"
    );
    cascadeWrap.appendChild = origCascadeAppend;
    assert.equal(cascadeParentAppends, 1, "isHtmlRoot path with detached query host must still mount once");
    assert.equal(cascadeWrap.style.getPropertyValue("background-color"), "rgb(238, 238, 238)", "isHtmlRoot body rule applies to parent");
    assert.equal(cascadeWrap.querySelector("p.mmail-lead").style.getPropertyValue("color"), "rgb(34, 34, 34)", "isHtmlRoot body p rule applies");
    const boxEl = cascadeWrap.querySelector(".mmail-box");
    assert.equal(boxEl.style.getPropertyValue("color"), "rgb(85, 85, 85)", "inline !important beats sheet !important");
    assert.equal(boxEl.style.getPropertyValue("padding-left"), "5px", "sheet !important shorthand overrides earlier inline longhand");
    assert.equal(boxEl.style.getPropertyValue("padding-top"), "5px", "sheet !important shorthand applies all sides");
    const fbEl = cascadeWrap.querySelector(".mmail-fb");
    assert.equal(fbEl.style.getPropertyValue("color"), "rgb(18, 52, 86)", "invalid winning CSS value falls back to prior valid value");
    assert.equal(fbEl.style.getPropertyValue("padding-left"), "20px", "invalid longhand value over shorthand falls back to prior valid longhand");

    // 5b. Regressions: border/border-top: none clearing, shorthand/longhand invalid cross-interleaving, 4-longhand + valid/invalid shorthand
    const regWrap = document.createElement("div");
    regWrap.className = "body is-html";
    sanitizer.append(
      regWrap,
      '<style>' +
        '.b1 { border: 1px solid #cccccc; }' +
        '.b2 { border-top: 2px solid #cccccc; }' +
        '.p1 { padding: 10px; }' +
        '.p1 { padding: 5px !important; }' +
        '.bg1 { background-color: #ff0000; }' +
        '.m1 { margin-top: 20px; }' +
        '.p2 { padding: 10px; }' +
        '.p2 { padding: auto !important; }' +
        '.lh4 { padding-top: 10px; padding-right: 10px; padding-bottom: 10px; padding-left: 10px; padding: 20px; }' +
      '</style>' +
      '<div class="b1" style="border: none">b1</div>' +
      '<div class="b2" style="border-top: none">b2</div>' +
      '<div class="p1" style="padding-left: 20px; padding-left: bogus !important">p1</div>' +
      '<div class="bg1" style="background: #00ff00; background-color: notacolor">bg1</div>' +
      '<div class="m1" style="margin: 5px; margin-top: bogus">m1</div>' +
      '<div class="p2" style="padding-left: 20px">p2</div>' +
      '<div class="lh4" style="padding: bogus">lh4</div>',
      "received"
    );
    const b1 = regWrap.querySelector(".mmail-b1");
    assert.notEqual(b1.style.getPropertyValue("border-top-style"), "solid", "border: none must clear prior solid border");
    assert.notEqual(b1.style.getPropertyValue("border-top-width"), "1px", "border: none must not revert to prior 1px width");
    assert.ok(b1.style.getPropertyValue("border") === "" || b1.style.getPropertyValue("border") === "none", "border: none must remain cleared");
    const b2 = regWrap.querySelector(".mmail-b2");
    assert.notEqual(b2.style.getPropertyValue("border-top-style"), "solid", "border-top: none must clear prior solid border-top");
    assert.notEqual(b2.style.getPropertyValue("border-top-width"), "2px", "border-top: none must not revert to prior 2px width");
    assert.ok(b2.style.getPropertyValue("border-top") === "" || b2.style.getPropertyValue("border-top") === "none", "border-top: none must remain cleared");
    const p1 = regWrap.querySelector(".mmail-p1");
    assert.equal(p1.style.getPropertyValue("padding-left"), "5px", "invalid !important longhand must not revive pre-shorthand longhand");
    assert.equal(p1.style.getPropertyValue("padding-top"), "5px", "shorthand !important remains intact");
    const bg1 = regWrap.querySelector(".mmail-bg1");
    assert.equal(bg1.style.getPropertyValue("background-color") || bg1.style.getPropertyValue("background"), "rgb(0, 255, 0)", "invalid background-color must not revive pre-shorthand background-color");
    const m1 = regWrap.querySelector(".mmail-m1");
    assert.equal(m1.style.getPropertyValue("margin-top"), "5px", "invalid margin-top must not revive pre-shorthand margin-top");
    const p2 = regWrap.querySelector(".mmail-p2");
    assert.equal(p2.style.getPropertyValue("padding-left"), "20px", "invalid shorthand !important must not clobber earlier valid longhand");
    assert.equal(p2.style.getPropertyValue("padding-top"), "10px", "earlier valid shorthand sides remain intact");
    const lh4 = regWrap.querySelector(".mmail-lh4");
    assert.equal(lh4.style.getPropertyValue("padding-top"), "20px", "invalid inline shorthand must preserve prior valid shorthand over 4 longhands");
    assert.equal(lh4.style.getPropertyValue("padding-left"), "20px", "invalid inline shorthand must preserve prior valid shorthand on all sides");

    // DoS rule-cap (600 ok vs 601 formattingLimited) and mail-template 100k throw limit
    const rules600 = "<style>" + Array.from({ length: 600 }, (_, i) => `.r${i}{color:#111}`).join("") + "</style><p class='r0'>ok</p>";
    const rules601 = "<style>" + Array.from({ length: 601 }, (_, i) => `.r${i}{color:#111}`).join("") + "</style><p class='r0'>ok</p>";
    const capWrap1 = document.createElement("div");
    const capWrap2 = document.createElement("div");
    assert.equal(sanitizer.append(capWrap1, rules600, "received").formattingLimited, false, "600 rules stay within received cap");
    assert.equal(sanitizer.append(capWrap2, rules601, "received").formattingLimited, true, "601 rules set formattingLimited");
    const tplWrap = document.createElement("div");
    const tplOver = "<style>" + `.t{color:#111;${"margin:0;".repeat(200)}}` + "</style>" + "<p class='t'>x</p>".repeat(80);
    assert.throws(() => sanitizer.append(tplWrap, tplOver, "mail-template"), /Quoted HTML style limit exceeded/);

    console.log(
      `check-mail-html-sanitizer-perf: OK (` +
      `200KB append+mount=${elapsedMs.toFixed(1)}ms, ` +
      `250KB/600-rule/1500+el=${largeMs.toFixed(1)}ms, ` +
      `elements=${largeElements.length}, quotes=${quoteElements.length}, ` +
      `setPropCalls=${setPropCalls}, liveAppends=${liveParentAppends}, ` +
      `layoutGcs=${gcsCalls}, layoutRects=${rectCalls}, secondTemplateParses=${secondTemplateParses}, blockedUnique=${blockedSrcs.length})`
    );
  } finally {
    h.dom.window.close();
  }
})();
