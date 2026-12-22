"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const root = path.resolve(__dirname, "..");

function readNormalized(relPath) {
  return fs.readFileSync(path.join(root, relPath), "utf8").replace(/\r\n/g, "\n");
}

function makeClassList(initial = []) {
  const set = new Set(initial);
  return {
    add(...names) { names.forEach(n => set.add(n)); },
    remove(...names) { names.forEach(n => set.delete(n)); },
    contains(name) { return set.has(name); },
    toggle(name, force) {
      if (force === undefined) {
        if (set.has(name)) { set.delete(name); return false; }
        set.add(name);
        return true;
      }
      if (force) set.add(name);
      else set.delete(name);
      return Boolean(force);
    },
  };
}

function makeElement(tagName, extra = {}) {
  const listeners = new Map();
  const attrs = new Map();
  const styleMap = new Map();
  const el = {
    tagName: tagName.toUpperCase(),
    hidden: false,
    textContent: "",
    type: extra.type || "",
    isContentEditable: Boolean(extra.isContentEditable),
    classList: makeClassList(extra.classes || []),
    style: {
      set width(v) { styleMap.set("width", String(v)); },
      get width() { return styleMap.get("width") || ""; },
      set height(v) { styleMap.set("height", String(v)); },
      get height() { return styleMap.get("height") || ""; },
      removeProperty(k) { styleMap.delete(k); },
    },
    setAttribute(k, v) { attrs.set(k, String(v)); },
    getAttribute(k) { return attrs.has(k) ? attrs.get(k) : null; },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    dispatchEvent(event) {
      if (!event.target) event.target = el;
      const list = listeners.get(event.type) || [];
      for (const fn of list) fn(event);
      return !event.defaultPrevented;
    },
    closest(selector) {
      const tags = selector.split(",").map(s => s.trim().toUpperCase());
      return tags.includes(el.tagName) ? el : null;
    },
    focus() {},
  };
  Object.defineProperties(el, Object.getOwnPropertyDescriptors(extra));
  return el;
}

function makeKeyEvent(key, target, mods = {}) {
  return {
    type: "keydown",
    key,
    target,
    altKey: Boolean(mods.altKey),
    ctrlKey: Boolean(mods.ctrlKey),
    metaKey: Boolean(mods.metaKey),
    defaultPrevented: false,
    propagationStopped: false,
    preventDefault() { this.defaultPrevented = true; },
    stopPropagation() { this.propagationStopped = true; },
  };
}

function createHarness() {
  const controls = makeElement("div");
  const previous = makeElement("button");
  const next = makeElement("button");
  const count = makeElement("p");
  const zoom = makeElement("output");
  const zoomIn = makeElement("button");
  const zoomOut = makeElement("button");
  const actual = makeElement("button");
  const fit = makeElement("button");
  const closeBtn = makeElement("button");
  const textInput = makeElement("input", { type: "text" });

  const image = makeElement("img", {
    naturalWidth: 1200,
    naturalHeight: 900,
    getBoundingClientRect() {
      const w = parseFloat(image.style.width) || 400;
      const h = parseFloat(image.style.height) || 300;
      return { left: 0, top: 0, width: w, height: h };
    },
  });

  const stage = makeElement("div", {
    clientWidth: 400,
    clientHeight: 300,
    scrollLeft: 0,
    scrollTop: 0,
    get scrollWidth() {
      const w = parseFloat(image.style.width) || 0;
      return Math.max(this.clientWidth, Math.ceil(w) + 24);
    },
    get scrollHeight() {
      const h = parseFloat(image.style.height) || 0;
      return Math.max(this.clientHeight, Math.ceil(h) + 24);
    },
    hasPointerCapture() { return false; },
    setPointerCapture() {},
    releasePointerCapture() {},
    getBoundingClientRect() {
      return { left: 0, top: 0, width: this.clientWidth, height: this.clientHeight };
    },
  });

  const selectors = {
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

  const dialog = makeElement("dialog", {
    open: true,
    querySelector(sel) { return selectors[sel] || null; },
  });

  const windowObj = { devicePixelRatio: 1 };
  const ctx = vm.createContext({
    window: windowObj,
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
  });
  vm.runInContext(readNormalized("renderer/image-preview.js"), ctx, { filename: "image-preview.js" });

  const selected = [];
  const preview = windowObj.morrowImagePreview.create(
    dialog,
    file => (String(file.mimeType || "").startsWith("image/") ? "image" : "other"),
    (email, file, getOwner) => {
      selected.push(file.id);
      preview.show(email, file, getOwner);
      preview.ready();
    },
  );

  return {
    dialog,
    stage,
    image,
    controls,
    previous,
    next,
    count,
    zoom,
    actual,
    fit,
    closeBtn,
    textInput,
    preview,
    selected,
  };
}

function testImagePreviewBehavior() {
  const h = createHarness();
  const multiEmail = {
    accountId: "acct-1",
    id: "msg-1",
    folderId: "INBOX",
    bodyEpoch: 1,
    attachments: [
      { id: "img-1", filename: "one.png", mimeType: "image/png" },
      { id: "img-2", filename: "two.png", mimeType: "image/png" },
      { id: "img-3", filename: "three.png", mimeType: "image/png" },
    ],
  };

  h.preview.show(multiEmail, multiEmail.attachments[0], () => multiEmail);
  h.preview.ready();
  assert.match(h.zoom.textContent, /^Fit · /);
  assert.equal(h.stage.classList.contains("can-pan-image"), false, "Fit mode should not overflow stage");

  // 1. Fit mode + multi-image: ArrowRight from Close button advances to img-2
  const rightFromClose = makeKeyEvent("ArrowRight", h.closeBtn);
  h.dialog.dispatchEvent(rightFromClose);
  assert.equal(rightFromClose.defaultPrevented, true, "ArrowRight in Fit mode with multiple images should be handled");
  assert.deepEqual(h.selected, ["img-2"], "ArrowRight in Fit mode should navigate to next image");

  // 2. Fit mode + multi-image: ArrowRight from stage advances to img-3
  const rightFromStage = makeKeyEvent("ArrowRight", h.stage);
  h.dialog.dispatchEvent(rightFromStage);
  assert.equal(rightFromStage.defaultPrevented, true, "ArrowRight on stage in Fit mode should navigate");
  assert.deepEqual(h.selected, ["img-2", "img-3"]);

  // 3. Boundary safety at last image: ArrowRight does not throw or call selectFile
  const rightAtEnd = makeKeyEvent("ArrowRight", h.stage);
  h.dialog.dispatchEvent(rightAtEnd);
  assert.equal(h.selected.length, 2, "ArrowRight at last image should not navigate past end");

  // 4. ArrowLeft goes back to img-2
  const leftFromStage = makeKeyEvent("ArrowLeft", h.stage);
  h.dialog.dispatchEvent(leftFromStage);
  assert.equal(leftFromStage.defaultPrevented, true);
  assert.deepEqual(h.selected, ["img-2", "img-3", "img-2"]);

  // 5. Text input and modifier keys must never be hijacked
  const rightInInput = makeKeyEvent("ArrowRight", h.textInput);
  h.dialog.dispatchEvent(rightInInput);
  assert.equal(rightInInput.defaultPrevented, false, "ArrowRight in text input must not be intercepted");
  assert.equal(h.selected.length, 3);

  const altRight = makeKeyEvent("ArrowRight", h.stage, { altKey: true });
  h.dialog.dispatchEvent(altRight);
  assert.equal(altRight.defaultPrevented, false, "Alt+ArrowRight must not be intercepted");

  // 6. Double-click on image toggles Fit -> 100% -> Fit
  h.image.dispatchEvent({ type: "dblclick", target: h.image });
  assert.equal(h.zoom.textContent, "100%", "double-click in Fit mode should switch to 100%");
  assert.equal(h.actual.getAttribute("aria-pressed"), "true");
  assert.equal(h.fit.getAttribute("aria-pressed"), "false");
  assert.equal(h.stage.classList.contains("can-pan-image"), true, "1200x900 image at 100% in 400x300 stage should pan");

  // 7. While zoomed (manual/pan mode), ArrowRight on stage pans instead of switching images
  const scrollBefore = h.stage.scrollLeft;
  const panRight = makeKeyEvent("ArrowRight", h.stage);
  h.dialog.dispatchEvent(panRight);
  assert.equal(panRight.defaultPrevented, true);
  assert.equal(h.stage.scrollLeft, scrollBefore + 48, "ArrowRight on stage while zoomed must pan right");
  assert.equal(h.selected.length, 3, "ArrowRight while zoomed must NOT switch images");

  // While zoomed, ArrowRight on closeBtn does not switch images or intercept
  const arrowCloseZoomed = makeKeyEvent("ArrowRight", h.closeBtn);
  h.dialog.dispatchEvent(arrowCloseZoomed);
  assert.equal(arrowCloseZoomed.defaultPrevented, false, "ArrowRight on closeBtn while zoomed must not be intercepted");
  assert.equal(h.selected.length, 3);

  // Double-click again returns to Fit mode and resets scroll
  h.image.dispatchEvent({ type: "dblclick", target: h.image });
  assert.match(h.zoom.textContent, /^Fit · /, "second double-click should return to Fit mode");
  assert.equal(h.fit.getAttribute("aria-pressed"), "true");
  assert.equal(h.actual.getAttribute("aria-pressed"), "false");
  assert.equal(h.stage.scrollLeft, 0);
  assert.equal(h.stage.scrollTop, 0);

  // 8. Single-image Fit mode preserves existing contract: ArrowRight on closeBtn is NOT intercepted
  const singleEmail = {
    accountId: "acct-1",
    id: "msg-2",
    folderId: "INBOX",
    bodyEpoch: 1,
    attachments: [{ id: "only-1", filename: "solo.png", mimeType: "image/png" }],
  };
  h.preview.show(singleEmail, singleEmail.attachments[0], () => singleEmail);
  h.preview.ready();
  const singleArrowOnClose = makeKeyEvent("ArrowRight", h.closeBtn);
  h.dialog.dispatchEvent(singleArrowOnClose);
  assert.equal(singleArrowOnClose.defaultPrevented, false, "single-image ArrowRight on Close button must not be intercepted");

  // Hidden image ignores dblclick
  h.image.hidden = true;
  const zoomBeforeHiddenDbl = h.zoom.textContent;
  h.image.dispatchEvent({ type: "dblclick", target: h.image });
  assert.equal(h.zoom.textContent, zoomBeforeHiddenDbl, "hidden image must ignore dblclick");
}

function testCssFocusAndForcedColors() {
  const imageCss = readNormalized("renderer/image-preview.css");
  assert.match(
    imageCss,
    /\.image-preview-controls\s+button:focus-visible\s*\{[^}]*outline:\s*2px\s+solid\b/s,
    "image-preview.css must define high-contrast :focus-visible outline for control buttons",
  );
  assert.match(
    imageCss,
    /#attachment-preview-stage\.is-image:focus-visible\s*\{[^}]*outline:\s*2px\s+solid\b/s,
    "image-preview.css must define :focus-visible outline for image stage",
  );
  assert.match(
    imageCss,
    /@media\s*\(\s*forced-colors:\s*active\s*\)\s*\{[\s\S]*outline:\s*2px\s+solid\s+Highlight\b/,
    "image-preview.css must support @media (forced-colors: active) with Highlight focus outline",
  );

  const findCss = readNormalized("renderer/reader-find.css");
  assert.match(
    findCss,
    /\.reader-find\s+input:focus-visible[\s\S]*\.reader-find\s+button:focus-visible\s*\{[^}]*outline:\s*2px\s+solid\b/s,
    "reader-find.css must define high-contrast :focus-visible outline for input and buttons",
  );
  assert.match(
    findCss,
    /@media\s*\(\s*forced-colors:\s*active\s*\)\s*\{[\s\S]*outline:\s*2px\s+solid\s+Highlight\b/,
    "reader-find.css must support @media (forced-colors: active) with Highlight focus outline",
  );
  assert.match(
    findCss,
    /@media\s*\(\s*forced-colors:\s*active\s*\)\s*\{[\s\S]*::highlight\(reader-find-current\)/,
    "reader-find.css must style ::highlight(reader-find-current) under forced-colors",
  );
}

function testSecurityAndFeatureCatalog() {
  const previewJs = readNormalized("renderer/image-preview.js");
  assert.doesNotMatch(previewJs, /\binnerHTML\b|\binsertAdjacentHTML\b/, "image-preview.js must not use innerHTML");

  const featureObj = JSON.parse(readNormalized("renderer/features/900-image-attachment-preview.json"));
  const expectedTuple = JSON.parse(readNormalized("scripts/check-boot-path/features/900-image-attachment-preview.json"));
  assert.deepEqual(
    [featureObj.id, featureObj.title, featureObj.category, featureObj.blurb],
    expectedTuple,
    "feature JSON and check-boot-path tuple must match exactly",
  );
  assert.match(featureObj.blurb, /double-click/i, "feature blurb must document double-click zoom toggle");
  assert.match(featureObj.blurb, /left and right arrow/i, "feature blurb must document Left/Right arrow navigation in Fit mode");
}

testImagePreviewBehavior();
testCssFocusAndForcedColors();
testSecurityAndFeatureCatalog();
console.log("PASS: check-uiux-w3-image-find (behavior, focus-visible, forced-colors, security, feature ADR)");
