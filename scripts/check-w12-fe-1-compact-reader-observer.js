#!/usr/bin/env node
"use strict";

const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const { JSDOM } = require("jsdom");

const root = path.join(__dirname, "..");
const compactMailPath = path.join(root, "renderer", "compact-mail.js");

function createHarness() {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "http://127.0.0.1/",
    runScripts: "outside-only",
  });
  const { window } = dom;
  const { document } = window;

  const openPopovers = new WeakSet();
  window.HTMLElement.prototype.showPopover = function () {
    openPopovers.add(this);
  };
  window.HTMLElement.prototype.hidePopover = function () {
    openPopovers.delete(this);
  };
  const origMatches = window.Element.prototype.matches;
  window.Element.prototype.matches = function (selector) {
    if (selector === ":popover-open") return openPopovers.has(this);
    return origMatches.call(this, selector);
  };

  const observers = [];
  class FakeResizeObserver {
    constructor(callback) {
      this.callback = callback;
      this.observed = new Set();
      this.disconnected = false;
      this.observeCalls = 0;
      this.disconnectCalls = 0;
      observers.push(this);
    }
    observe(target) {
      this.observeCalls += 1;
      if (!this.disconnected) this.observed.add(target);
    }
    unobserve(target) {
      this.observed.delete(target);
    }
    disconnect() {
      this.disconnectCalls += 1;
      this.disconnected = true;
      this.observed.clear();
    }
  }
  window.ResizeObserver = FakeResizeObserver;

  const src = fs.readFileSync(compactMailPath, "utf8");
  const ctx = dom.getInternalVMContext();
  ctx.ResizeObserver = FakeResizeObserver;
  vm.runInContext(src, ctx, { filename: "renderer/compact-mail.js" });

  function triggerResize(target) {
    let fired = 0;
    for (const obs of observers) {
      if (!obs.disconnected && obs.observed.has(target)) {
        obs.callback([{ target }], obs);
        fired += 1;
      }
    }
    return fired;
  }

  return {
    dom,
    window,
    document,
    observers,
    triggerResize,
    close: () => dom.window.close(),
  };
}

function createReaderPane(document, initialWidth = 640) {
  const pane = document.createElement("section");
  const bar = document.createElement("div");
  bar.className = "reader-actions";

  let width = initialWidth;
  Object.defineProperty(bar, "clientWidth", {
    get: () => width,
    configurable: true,
  });
  Object.defineProperty(bar, "scrollWidth", {
    get: () => width,
    configurable: true,
  });

  for (const action of ["reply", "reply-all", "forward", "archive", "move", "trash", "close-reader"]) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.dataset.action = action;
    btn.textContent = action;
    bar.appendChild(btn);
  }

  pane.appendChild(bar);
  document.body.appendChild(pane);

  return {
    pane,
    bar,
    setWidth(next) {
      width = next;
    },
  };
}

function runChecks() {
  const f = createHarness();
  try {
    // 1. Initial mount + idempotent re-entry must preserve active ResizeObserver and responsive folding <375px.
    const first = createReaderPane(f.document, 640);
    f.window.morrowCompactMail.mountReader(first.pane);

    assert.equal(first.bar.classList.contains("compact-reader"), true, "initial mount adds .compact-reader");
    assert.equal(f.observers.length, 1, "initial mount creates one ResizeObserver");
    const obs1 = f.observers[0];
    assert.equal(obs1.disconnected, false, "obs1 stays active after initial mount");
    assert.equal(obs1.observed.has(first.bar), true, "obs1 observes first bar");

    const secondary1 = first.bar.querySelector(":scope > .compact-reader-secondary");
    const morePopup1 = first.bar.querySelector("#compact-reader-more");
    const overflow1 = morePopup1.querySelector(".compact-reader-secondary");
    const forward1 = first.bar.querySelector('[data-action="forward"]');
    const archive1 = first.bar.querySelector('[data-action="archive"]');
    const move1 = first.bar.querySelector('[data-action="move"]');

    assert.equal(forward1.parentNode, secondary1, "at 640px forward starts in secondary bar");
    assert.equal(archive1.parentNode, secondary1, "at 640px archive starts in secondary bar");
    assert.equal(move1.parentNode, secondary1, "at 640px move starts in secondary bar");

    // Re-entrant mountReader(pane) on already-mounted .compact-reader
    f.window.morrowCompactMail.mountReader(first.pane);
    assert.equal(f.observers.length, 1, "re-entry must not allocate a duplicate observer");
    assert.equal(obs1.disconnected, false, "re-entry must NOT disconnect active ResizeObserver");
    assert.equal(obs1.observed.has(first.bar), true, "obs1 must remain observing first bar after re-entry");

    // Resize below 375px and verify layout() still fires and folds forward/archive/move into overflow
    first.setWidth(320);
    const firedNarrow = f.triggerResize(first.bar);
    assert.equal(firedNarrow, 1, "resize callback must still fire after re-entrant mountReader");
    assert.equal(forward1.parentNode, overflow1, "at 320px (<375px) forward must fold into overflow");
    assert.equal(archive1.parentNode, overflow1, "at 320px archive must fold into overflow");
    assert.equal(move1.parentNode, overflow1, "at 320px move must fold into overflow");

    // Resize back to wide (640px) and verify actions unfold back to secondary bar
    first.setWidth(640);
    const firedWide = f.triggerResize(first.bar);
    assert.equal(firedWide, 1, "resize callback must fire when expanding back to 640px");
    assert.equal(forward1.parentNode, secondary1, "at 640px forward unfolds back to secondary bar");
    assert.equal(archive1.parentNode, secondary1, "at 640px archive unfolds back to secondary bar");
    assert.equal(move1.parentNode, secondary1, "at 640px move unfolds back to secondary bar");

    // 2. Switching to a new pane must disconnect old observer and bind a new observer to the new pane
    const second = createReaderPane(f.document, 640);
    f.window.morrowCompactMail.mountReader(second.pane);

    assert.equal(obs1.disconnected, true, "switching to a new pane must disconnect old pane observer");
    assert.equal(f.observers.length, 2, "new pane creates a new ResizeObserver");
    const obs2 = f.observers[1];
    assert.equal(obs2.disconnected, false, "obs2 is active for new pane");
    assert.equal(obs2.observed.has(second.bar), true, "obs2 observes new pane bar");

    const overflow2 = second.bar.querySelector("#compact-reader-more .compact-reader-secondary");
    const forward2 = second.bar.querySelector('[data-action="forward"]');
    second.setWidth(320);
    assert.equal(f.triggerResize(second.bar), 1, "new pane resize triggers layout()");
    assert.equal(forward2.parentNode, overflow2, "new pane folds forward into overflow at 320px");

    // 3. Mounting a pane with no .reader-actions must disconnect the previous observer cleanly
    const emptyPane = f.document.createElement("section");
    f.document.body.appendChild(emptyPane);
    f.window.morrowCompactMail.mountReader(emptyPane);
    assert.equal(obs2.disconnected, true, "mounting pane without .reader-actions disconnects previous observer");
    assert.equal(f.observers.length, 2, "empty pane does not allocate a new observer");

    console.log("PASS: W12-FE-1 compact-mail mountReader observer retention & pane-switch cleanup verified");
  } finally {
    f.close();
  }
}

runChecks();
