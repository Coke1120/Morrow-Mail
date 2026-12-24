// Regression checks for Phase 2 Wave 3 Slice B (P2-W3-B):
// 1. reader-table-columns.js: short-circuit 0-<th> newsletters before inert <template> / parkStyles(html)
//    while preserving 100% of <th> data-table copy and security checks.
// 2. reader-links.js: pre-filter hidden/detached/clipped/invalid anchors before getClientRects()
//    while preserving visible links, inline overflow:hidden links, and phishing/zero-rect rejections.
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");
const readLf = rel => fs.readFileSync(path.join(root, rel), "utf8").replace(/\r?\n/g, "\n");
const sanitizerSrc = readLf("renderer/mail-html-sanitizer.js");
const tableColsSrc = readLf("renderer/reader-table-columns.js");
const readerLinksSrc = readLf("renderer/reader-links.js");

function makeTableHarness(t, { withSanitizer = true } = {}) {
  const dom = new JSDOM('<!doctype html><html><body><main id="reader"></main></body></html>');
  const { window } = dom;
  t.after(() => window.close());
  const clipboard = [];
  Object.defineProperty(window.navigator, "clipboard", {
    value: { async writeText(text) { clipboard.push(text); } },
  });
  const ctx = vm.createContext({
    window, document: window.document, URL: window.URL,
    matchMedia: () => ({ matches: false }), console,
  });
  if (withSanitizer) vm.runInContext(sanitizerSrc, ctx);
  vm.runInContext(tableColsSrc, ctx);
  return {
    window,
    document: window.document,
    reader: window.document.getElementById("reader"),
    sanitizer: window.morrowMailSanitizer || null,
    tableCols: window.morrowReaderTableColumns,
    clipboard,
  };
}

test("reader-table-columns: 80-table 0-<th> newsletter does 0 <template> re-parses, 0 parkStyles, 0 getComputedStyle", t => {
  const { window, document, reader, sanitizer, tableCols } = makeTableHarness(t);
  const filler = "Quarterly digest layout cell content. ".repeat(12);
  const newsletter = "<div>" + Array.from({ length: 80 }, (_, i) =>
    `<table role="presentation" width="600"><tbody>` +
    `<tr><td colspan="2" scope="col">${filler} #${i}</td></tr>` +
    `<tr><td><span hidden>Meta</span>Row ${i}</td><td>Col B</td></tr>` +
    `</tbody></table>`
  ).join("\n") + "</div>";

  const wrapper = document.createElement("div");
  wrapper.className = "body is-html";
  reader.appendChild(wrapper);
  sanitizer.append(wrapper, newsletter, "received", { remoteImages: false });
  assert.equal(wrapper.querySelectorAll("table").length, 80);
  assert.equal(wrapper.querySelector("table th"), null);

  let templateCreates = 0;
  let parkCalls = 0;
  let gcsCalls = 0;
  const origCreate = document.createElement.bind(document);
  document.createElement = (tag, opts) => {
    if (String(tag).toLowerCase() === "template") templateCreates += 1;
    return origCreate(tag, opts);
  };
  const origGcs = window.getComputedStyle.bind(window);
  window.getComputedStyle = (...args) => { gcsCalls += 1; return origGcs(...args); };

  tableCols.mount(wrapper, newsletter, html => { parkCalls += 1; return sanitizer.parkStyles(html); });

  assert.equal(templateCreates, 0, "0-<th> newsletter must perform 0 <template> re-parses");
  assert.equal(parkCalls, 0, "0-<th> newsletter must not call parkStyles(html)");
  assert.equal(gcsCalls, 0, "0-<th> newsletter must not call getComputedStyle");
  assert.equal(reader.querySelectorAll("[data-reader-table-columns]").length, 0);
});

test("reader-table-columns: <th> data tables keep copy UX, nested rejection, and inert <template> security fallback", async t => {
  const { window, document, reader, sanitizer, tableCols, clipboard } = makeTableHarness(t);
  const validTable =
    '<table><thead><tr><th scope="col">Order</th><th scope="col">Hub</th></tr></thead>' +
    '<tbody><tr><td>00142</td><td>North</td></tr></tbody></table>';
  const nestedInLayout = `<table><tbody><tr><td>Layout</td><td>${validTable}</td></tr></tbody></table>`;
  const oversizedSpan =
    '<table><thead><tr><th>Waybill</th><th>Bay</th></tr></thead>' +
    '<tbody><tr><td colspan="25">00817</td><td>North</td></tr></tbody></table>';
  const html = validTable + nestedInLayout + oversizedSpan;

  const wrapper = document.createElement("div");
  reader.appendChild(wrapper);
  sanitizer.append(wrapper, html, "received", { remoteImages: false });

  let templateCreates = 0;
  const origCreate = document.createElement.bind(document);
  document.createElement = (tag, opts) => {
    if (String(tag).toLowerCase() === "template") templateCreates += 1;
    return origCreate(tag, opts);
  };

  tableCols.mount(wrapper, html, sanitizer.parkStyles);
  const entries = Array.from(reader.querySelectorAll("[data-reader-table-columns]"));
  assert.equal(entries.length, 2, "valid table and oversized-span table mount controls; nested table declined");

  // Clean data table copies without needing <template> re-parse
  entries[0].open = true;
  entries[0].dispatchEvent(new window.Event("toggle"));
  const checks = Array.from(entries[0].querySelectorAll("input[type=checkbox]"));
  checks[0].click();
  checks[1].click();
  entries[0].querySelector("button").click();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(clipboard, ["00142\tNorth"]);

  // Oversized colspan stripped by sanitizer still falls back to inert <template> and rejects copying
  entries[1].open = true;
  entries[1].dispatchEvent(new window.Event("toggle"));
  assert.ok(templateCreates >= 1, "dirty table still runs inert <template> sourceCheck fallback");
  assert.equal(entries[1].querySelector("button"), null);
  assert.match(entries[1].textContent, /copy it manually/);
});

test("reader-links: pre-filters hidden/detached/clipped/invalid anchors before getClientRects while preserving visible and phishing checks", t => {
  const dom = new JSDOM(
    '<!doctype html><html><body><div id="controls"></div><div id="body">' +
      '<a id="visible" href="https://example.com/ok" target="_blank"><span style="display:none">spoof</span>Real Link</a>' +
      '<span style="overflow:hidden"><a id="inline-ovf" href="https://example.com/inline" target="_blank" style="display:inline;overflow:hidden">Inline Link</a></span>' +
      '<a id="zero-rect" href="https://phish.invalid/zero" target="_blank">Zero Rect Phish</a>' +
      '<a id="self-hidden" hidden href="https://phish.invalid/hidden-attr" target="_blank">Hidden Attr</a>' +
      '<div hidden><a id="anc-hidden" href="https://phish.invalid/anc-hidden" target="_blank">Anc Hidden</a></div>' +
      '<div style="display:none"><a id="disp-none" href="https://phish.invalid/disp-none" target="_blank">Display None</a></div>' +
      '<div style="opacity:0"><a id="opacity-zero" href="https://phish.invalid/opacity-zero" target="_blank">Opacity Zero</a></div>' +
      '<div style="content-visibility:hidden"><a id="cv-hidden" href="https://phish.invalid/cv-hidden" target="_blank">CV Hidden</a></div>' +
      '<div style="visibility:hidden"><a id="vis-hidden" href="https://phish.invalid/vis-hidden" target="_blank">Vis Hidden</a></div>' +
      '<div style="display:block;overflow:hidden;height:0px"><a id="clipped" href="https://phish.invalid/clipped" target="_blank">Clipped Phish</a></div>' +
      '<a id="bad-url" href="not a url" target="_blank">Bad URL</a>' +
    '</div></body></html>',
    { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true },
  );
  const { window } = dom;
  const { document } = window;
  t.after(() => window.close());
  window.HTMLDialogElement.prototype.showModal = function () { this.open = true; this.setAttribute("open", ""); };
  window.HTMLDialogElement.prototype.close = function () { this.open = false; this.removeAttribute("open"); };

  const rectCalls = new Map();
  for (const a of document.querySelectorAll("a")) {
    rectCalls.set(a.id, 0);
    a.getClientRects = function () {
      rectCalls.set(a.id, rectCalls.get(a.id) + 1);
      return a.id === "zero-rect" ? [{ width: 0, height: 0 }] : [{ width: 80, height: 16 }];
    };
  }
  const origGcs = window.getComputedStyle.bind(window);
  const gcsIds = new Set();
  window.getComputedStyle = (el, pseudo) => {
    if (el && el.id) gcsIds.add(el.id);
    return origGcs(el, pseudo);
  };

  vm.runInContext(readerLinksSrc, dom.getInternalVMContext());
  const body = document.getElementById("body");
  const controls = document.getElementById("controls");
  window.morrowReaderLinks.mount(body, () => true, controls);
  controls.querySelector(".reader-links-trigger").click();

  const items = Array.from(document.querySelectorAll("#reader-links-dialog li")).map(li => ({
    label: li.querySelector("strong").textContent,
    href: li.querySelector("code").textContent,
  }));
  assert.deepEqual(items, [
    { label: "Real Link", href: "https://example.com/ok" },
    { label: "Inline Link", href: "https://example.com/inline" },
  ]);

  // Hidden/clipped/invalid anchors must NOT trigger getClientRects() layout reads
  for (const id of ["self-hidden", "anc-hidden", "disp-none", "opacity-zero", "cv-hidden", "vis-hidden", "clipped", "bad-url"]) {
    assert.equal(rectCalls.get(id), 0, `${id} must be filtered before getClientRects()`);
  }
  // HTML [hidden] and invalid-URL anchors also skip getComputedStyle()
  for (const id of ["self-hidden", "anc-hidden", "bad-url"]) {
    assert.equal(gcsIds.has(id), false, `${id} must skip getComputedStyle()`);
  }
  // Visible and zero-rect visible-CSS anchors still verify getClientRects()
  assert.equal(rectCalls.get("visible"), 1);
  assert.equal(rectCalls.get("inline-ovf"), 1);
  assert.equal(rectCalls.get("zero-rect"), 1);

  // Detached root returns 0 links and 0 getClientRects() reads
  window.morrowReaderLinks.clear();
  body.remove();
  window.morrowReaderLinks.mount(body, () => true, controls);
  controls.querySelector(".reader-links-trigger").click();
  assert.equal(document.getElementById("reader-links-dialog"), null, "detached root must not open dialog");
  assert.equal(rectCalls.get("visible"), 1, "detached root must not re-read getClientRects()");
  window.morrowReaderLinks.clear();
});
