#!/usr/bin/env node
"use strict";

const assert = require("assert");
const fs = require("fs");
const path = require("path");
const vm = require("vm");
const { JSDOM } = require("jsdom");

const root = path.join(__dirname, "..");
const compactMailPath = path.join(root, "renderer", "compact-mail.js");
const compactCssPath = path.join(root, "renderer", "compact-mail.css");
const rendererFeaturePath = path.join(root, "renderer", "features", "900-compact-mail-controls.json");
const bootFeaturePath = path.join(root, "scripts", "check-boot-path", "features", "900-compact-mail-controls.json");

function createHarness() {
  const dom = new JSDOM("<!doctype html><html><body></body></html>", {
    url: "http://127.0.0.1/",
    runScripts: "outside-only",
  });
  const { window } = dom;
  const { document } = window;

  const openPopovers = new WeakSet();
  window.HTMLElement.prototype.showPopover = function () {
    if (openPopovers.has(this)) return;
    openPopovers.add(this);
    this.dispatchEvent(new window.Event("toggle"));
  };
  window.HTMLElement.prototype.hidePopover = function () {
    if (!openPopovers.has(this)) return;
    openPopovers.delete(this);
    this.dispatchEvent(new window.Event("toggle"));
  };
  window.HTMLElement.prototype.getClientRects = function () {
    if (this.hidden || this.closest?.("[hidden]")) return [];
    return [{ left: 12, top: 12, right: 92, bottom: 40, width: 80, height: 28 }];
  };
  window.HTMLElement.prototype.getBoundingClientRect = function () {
    return { left: 12, top: 12, right: 92, bottom: 40, width: 80, height: 28 };
  };
  const origMatches = window.Element.prototype.matches;
  window.Element.prototype.matches = function (selector) {
    if (selector === ":popover-open") return openPopovers.has(this);
    if (selector === ".compact-menu:popover-open") {
      return this.classList.contains("compact-menu") && openPopovers.has(this);
    }
    return origMatches.call(this, selector);
  };
  const origQueryAll = window.Document.prototype.querySelectorAll;
  window.Document.prototype.querySelectorAll = function (selector) {
    if (selector === ".compact-menu:popover-open") {
      return [...origQueryAll.call(this, ".compact-menu")].filter(el => openPopovers.has(el));
    }
    return origQueryAll.call(this, selector);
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

function createReaderPane(document, initialWidth = 640, { withViewToggles = false } = {}) {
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

  if (withViewToggles) {
    const summaryActions = document.createElement("div");
    summaryActions.className = "reader-summary-actions";
    const contrast = document.createElement("button");
    contrast.type = "button";
    contrast.className = "ghost reader-contrast";
    contrast.textContent = "High contrast body";
    contrast.setAttribute("aria-pressed", "false");
    contrast.addEventListener("click", () => {
      const next = contrast.getAttribute("aria-pressed") !== "true";
      contrast.setAttribute("aria-pressed", String(next));
    });
    const plain = document.createElement("button");
    plain.type = "button";
    plain.className = "ghost";
    plain.dataset.action = "plain-body";
    plain.textContent = "Show plain-text version";
    plain.setAttribute("aria-pressed", "false");
    plain.addEventListener("click", () => {
      const next = plain.getAttribute("aria-pressed") !== "true";
      plain.setAttribute("aria-pressed", String(next));
      plain.textContent = next ? "Show HTML version" : "Show plain-text version";
    });
    const readerWidth = document.createElement("button");
    readerWidth.type = "button";
    readerWidth.className = "ghost reader-width";
    readerWidth.textContent = "Comfortable width";
    readerWidth.addEventListener("click", () => {
      readerWidth.textContent = readerWidth.textContent === "Original width" ? "Comfortable width" : "Original width";
    });
    summaryActions.append(contrast, plain, readerWidth);
    bar.appendChild(summaryActions);
  }

  const labels = {
    reply: "Reply",
    "reply-all": "Reply All",
    forward: "Forward",
    archive: "Archive",
    move: "Move",
    trash: "Delete",
    "close-reader": "Close",
  };
  for (const action of ["reply", "reply-all", "forward", "archive", "move", "trash", "close-reader"]) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.dataset.action = action;
    btn.textContent = labels[action];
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

function createInboxToolbar(document) {
  const head = document.createElement("div");
  head.id = "list-head";
  const tools = document.createElement("div");
  tools.className = "list-tools";
  const filterRow = document.createElement("div");
  filterRow.className = "list-filter";
  const quick = document.createElement("input");
  quick.id = "list-filter";
  quick.placeholder = "Filter downloaded view";
  filterRow.appendChild(quick);
  tools.appendChild(filterRow);
  head.appendChild(tools);

  const listCoverage = document.createElement("p");
  listCoverage.id = "list-coverage";
  const retrievalStatus = document.createElement("p");
  retrievalStatus.id = "retrieval-status";
  const retrievalCancel = document.createElement("button");
  retrievalCancel.id = "retrieval-cancel-reveal";
  head.append(listCoverage, retrievalStatus, retrievalCancel);

  const filterChip = document.createElement("button");
  filterChip.id = "filter-chip";
  filterChip.hidden = true;
  const toMe = document.createElement("button");
  toMe.id = "list-to-me";
  toMe.textContent = "To Me";
  const hasFiles = document.createElement("button");
  hasFiles.id = "list-has-files";
  hasFiles.textContent = "Has files";

  const recipient = document.createElement("details");
  recipient.id = "recipient-filter";
  const recSummary = document.createElement("summary");
  recSummary.textContent = "Filter by recipient";
  const recForm = document.createElement("form");
  recForm.id = "recipient-filter-form";
  const recInput = document.createElement("input");
  recInput.id = "recipient-filter-address";
  const recClear = document.createElement("button");
  recClear.id = "recipient-filter-clear";
  recClear.type = "button";
  recClear.textContent = "Clear recipient";
  const recError = document.createElement("p");
  recError.id = "recipient-filter-error";
  recForm.append(recInput, recClear);
  recipient.append(recSummary, recForm, recError);

  const searchForm = document.createElement("form");
  searchForm.id = "search-form";
  const searchQuery = document.createElement("input");
  searchQuery.id = "search-query";
  searchForm.appendChild(searchQuery);
  const scope = document.createElement("details");
  scope.id = "search-scope";
  const scopeSummary = document.createElement("summary");
  scopeSummary.textContent = "Scope";
  const savedSearch = document.createElement("select");
  savedSearch.id = "saved-search";
  const savedSearchRun = document.createElement("button");
  savedSearchRun.id = "saved-search-run";
  savedSearchRun.type = "button";
  savedSearchRun.textContent = "Run";
  scope.append(scopeSummary, savedSearch, savedSearchRun);
  const searchDates = document.createElement("details");
  searchDates.id = "search-dates";
  const datesSummary = document.createElement("summary");
  datesSummary.textContent = "Dates";
  searchDates.appendChild(datesSummary);

  head.append(filterChip, toMe, hasFiles, recipient, searchForm, scope, searchDates);
  document.body.appendChild(head);
  return { head, quick, filterChip, toMe, hasFiles, recipient };
}

function runChecks() {
  const f = createHarness();
  try {
    // 1. Initial mount + idempotent re-entry must preserve active ResizeObserver and responsive folding <375px.
    const first = createReaderPane(f.document, 640, { withViewToggles: true });
    f.window.morrowCompactMail.mountReader(first.pane);

    assert.equal(first.bar.classList.contains("compact-reader"), true, "initial mount adds .compact-reader");
    assert.equal(f.observers.length, 1, "initial mount creates one ResizeObserver");
    const obs1 = f.observers[0];
    assert.equal(obs1.disconnected, false, "obs1 stays active after initial mount");
    assert.equal(obs1.observed.has(first.bar), true, "obs1 observes first bar");

    const secondary1 = first.bar.querySelector(":scope > .compact-reader-secondary");
    const morePopup1 = first.bar.querySelector("#compact-reader-more");
    const moreTrigger1 = first.bar.querySelector("#compact-reader-more-open");
    const overflow1 = morePopup1.querySelector(".compact-reader-secondary");
    const forward1 = first.bar.querySelector('[data-action="forward"]');
    const archive1 = first.bar.querySelector('[data-action="archive"]');
    const move1 = first.bar.querySelector('[data-action="move"]');

    assert.equal(forward1.parentNode, secondary1, "at 640px forward starts in secondary bar");
    assert.equal(archive1.parentNode, secondary1, "at 640px archive starts in secondary bar");
    assert.equal(move1.parentNode, secondary1, "at 640px move starts in secondary bar");
    assert.equal(moreTrigger1.getAttribute("aria-label"), "More", "at 640px More has baseline aria-label");
    assert.equal(moreTrigger1.title, "More", "at 640px More has baseline title");
    assert.equal(moreTrigger1.getAttribute("data-overflow-count"), null, "at 640px More has no overflow count");

    // Re-entrant mountReader(pane) on already-mounted .compact-reader
    f.window.morrowCompactMail.mountReader(first.pane);
    assert.equal(f.observers.length, 1, "re-entry must not allocate a duplicate observer");
    assert.equal(obs1.disconnected, false, "re-entry must NOT disconnect active ResizeObserver");
    assert.equal(obs1.observed.has(first.bar), true, "obs1 must remain observing first bar after re-entry");

    // Resize to 500px (<520px, >=375px): Archive & Move fold into More with accessible summary
    first.setWidth(500);
    assert.equal(f.triggerResize(first.bar), 1, "resize callback fires at 500px");
    assert.equal(forward1.parentNode, secondary1, "at 500px forward stays in secondary bar");
    assert.equal(archive1.parentNode, overflow1, "at 500px archive folds into overflow");
    assert.equal(move1.parentNode, overflow1, "at 500px move folds into overflow");
    assert.equal(moreTrigger1.getAttribute("data-overflow-count"), "2", "at 500px overflow count is 2");
    assert.equal(moreTrigger1.getAttribute("aria-label"), "More (2 moved: Archive, Move)", "at 500px More announces moved actions");
    assert.equal(moreTrigger1.title, "More (2 moved: Archive, Move)", "at 500px More title lists moved actions");

    // Resize below 375px and verify layout() still fires and folds forward/archive/move into overflow
    first.setWidth(320);
    const firedNarrow = f.triggerResize(first.bar);
    assert.equal(firedNarrow, 1, "resize callback must still fire after re-entrant mountReader");
    assert.equal(forward1.parentNode, overflow1, "at 320px (<375px) forward must fold into overflow");
    assert.equal(archive1.parentNode, overflow1, "at 320px archive must fold into overflow");
    assert.equal(move1.parentNode, overflow1, "at 320px move must fold into overflow");
    assert.equal(moreTrigger1.getAttribute("data-overflow-count"), "3", "at 320px overflow count is 3");
    assert.equal(moreTrigger1.getAttribute("aria-label"), "More (3 moved: Forward, Archive, Move)", "at 320px More lists all 3 moved actions");
    assert.equal(moreTrigger1.title, "More (3 moved: Forward, Archive, Move)", "at 320px More title lists all 3 moved actions");

    // Resize back to wide (640px) and verify actions unfold back to secondary bar and More resets
    first.setWidth(640);
    const firedWide = f.triggerResize(first.bar);
    assert.equal(firedWide, 1, "resize callback must fire when expanding back to 640px");
    assert.equal(forward1.parentNode, secondary1, "at 640px forward unfolds back to secondary bar");
    assert.equal(archive1.parentNode, secondary1, "at 640px archive unfolds back to secondary bar");
    assert.equal(move1.parentNode, secondary1, "at 640px move unfolds back to secondary bar");
    assert.equal(moreTrigger1.getAttribute("data-overflow-count"), null, "unfolding clears data-overflow-count");
    assert.equal(moreTrigger1.getAttribute("aria-label"), "More", "unfolding restores baseline More aria-label");

    // 2. Reader View trigger pill active badge synchronization (0 -> 1 -> 2 -> 3 -> 0)
    const viewTrigger1 = first.bar.querySelector("#compact-reader-view-open");
    const viewPopup1 = first.bar.querySelector("#compact-reader-view");
    const contrastBtn = viewPopup1.querySelector("button.reader-contrast");
    const plainBtn = viewPopup1.querySelector('button[data-action="plain-body"]');
    const widthBtn = viewPopup1.querySelector("button.reader-width");

    assert.equal(viewTrigger1.textContent, "View", "View starts with clean label");
    assert.equal(viewTrigger1.getAttribute("aria-label"), "View", "View starts with clean aria-label");
    assert.equal(viewTrigger1.getAttribute("data-active-count"), null, "View starts with no active count");

    contrastBtn.click();
    assert.equal(viewTrigger1.textContent, "View · 1", "View shows active badge for 1 active control");
    assert.equal(viewTrigger1.getAttribute("aria-label"), "View (1 active)", "View updates aria-label for 1 active");
    assert.equal(viewTrigger1.getAttribute("data-active-count"), "1");
    assert.equal(viewTrigger1.classList.contains("is-active-filter"), true);

    plainBtn.click();
    assert.equal(viewTrigger1.textContent, "View · 2", "View increments to 2 active controls");
    assert.equal(viewTrigger1.getAttribute("aria-label"), "View (2 active)");

    widthBtn.click();
    assert.equal(viewTrigger1.textContent, "View · 3", "View includes Comfortable width mode (Original width text)");
    assert.equal(viewTrigger1.getAttribute("aria-label"), "View (3 active)");

    contrastBtn.click();
    plainBtn.click();
    widthBtn.click();
    assert.equal(viewTrigger1.textContent, "View", "View returns to 0 active cleanly");
    assert.equal(viewTrigger1.getAttribute("aria-label"), "View");
    assert.equal(viewTrigger1.getAttribute("data-active-count"), null);
    assert.equal(viewTrigger1.classList.contains("is-active-filter"), false);

    // 3. Popover keyboard focus cycle (Tab / Shift+Tab wrap, CJK IME Escape guard, Escape focus return)
    first.setWidth(500);
    assert.equal(f.triggerResize(first.bar), 1, "resize to 500px populates More overflow for focus wrap");
    morePopup1.showPopover();
    const moreFocusables = [...morePopup1.querySelectorAll("button:not(:disabled)")];
    assert.ok(moreFocusables.length >= 2, "More popover has multiple focusable actions");
    const firstItem = moreFocusables[0];
    const lastItem = moreFocusables[moreFocusables.length - 1];

    lastItem.focus();
    assert.equal(f.document.activeElement, lastItem);
    const tabForward = new f.window.KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    lastItem.dispatchEvent(tabForward);
    assert.equal(tabForward.defaultPrevented, true, "Tab from last popover item prevents escaping to background DOM");
    assert.equal(f.document.activeElement, firstItem, "Tab from last wraps cleanly to first popover item");

    const tabBackward = new f.window.KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true });
    firstItem.dispatchEvent(tabBackward);
    assert.equal(tabBackward.defaultPrevented, true, "Shift+Tab from first prevents escaping popover");
    assert.equal(f.document.activeElement, lastItem, "Shift+Tab from first wraps cleanly to last popover item");

    // IME composing Escape must NOT dismiss popover
    const imeEsc1 = new f.window.KeyboardEvent("keydown", { key: "Escape", isComposing: true, bubbles: true, cancelable: true });
    lastItem.dispatchEvent(imeEsc1);
    assert.equal(morePopup1.matches(":popover-open"), true, "isComposing Escape must not close popover");

    const imeEsc2 = new f.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    Object.defineProperty(imeEsc2, "keyCode", { value: 229 });
    lastItem.dispatchEvent(imeEsc2);
    assert.equal(morePopup1.matches(":popover-open"), true, "keyCode 229 Escape must not close popover");

    // Real Escape closes popover and returns focus to trigger
    const realEsc = new f.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    lastItem.dispatchEvent(realEsc);
    assert.equal(realEsc.defaultPrevented, true, "real Escape calls preventDefault");
    assert.equal(morePopup1.matches(":popover-open"), false, "real Escape closes popover");
    assert.equal(f.document.activeElement, moreTrigger1, "real Escape returns focus to trigger button");
    first.setWidth(640);
    assert.equal(f.triggerResize(first.bar), 1, "restore 640px after focus test");

    // 4. Inbox Filters trigger pill active badge synchronization (0 -> 1 -> 2 -> 3 -> 0)
    createInboxToolbar(f.document);
    f.window.morrowCompactMail.mountInbox();
    const filtersTrigger = f.document.getElementById("compact-filters-open");
    assert.equal(filtersTrigger.textContent, "Filters", "Filters starts clean");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters");
    assert.equal(filtersTrigger.getAttribute("data-active-count"), null);

    f.window.morrowCompactMail.paintInbox({ recipient: "", files: true, toMe: false });
    assert.equal(filtersTrigger.textContent, "Filters · 1", "Filters badge updates 0 -> 1");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters (1 active)");
    assert.equal(filtersTrigger.getAttribute("data-active-count"), "1");
    assert.equal(filtersTrigger.classList.contains("is-active-filter"), true);

    f.window.morrowCompactMail.paintInbox({ recipient: "To: billing@example.invalid", files: true, toMe: false });
    assert.equal(filtersTrigger.textContent, "Filters · 2", "Filters badge updates 1 -> 2");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters (2 active)");
    assert.equal(filtersTrigger.getAttribute("data-active-count"), "2");

    f.window.morrowCompactMail.paintInbox({ recipient: "To: billing@example.invalid", files: true, toMe: true });
    assert.equal(filtersTrigger.textContent, "Filters · 3", "Filters badge updates 2 -> 3");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters (3 active)");

    f.window.morrowCompactMail.paintInbox({ recipient: "", files: false, toMe: false });
    assert.equal(filtersTrigger.textContent, "Filters", "Filters badge resets 3 -> 0");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters");
    assert.equal(filtersTrigger.getAttribute("data-active-count"), null);
    assert.equal(filtersTrigger.classList.contains("is-active-filter"), false);

    // 5. Switching to a new pane must disconnect old observer and bind a new observer with 0 detached panels
    const second = createReaderPane(f.document, 640);
    first.pane.remove();
    f.window.morrowCompactMail.mountReader(second.pane);

    assert.equal(obs1.disconnected, true, "switching to a new pane must disconnect old pane observer");
    assert.equal(f.observers.length, 2, "new pane creates a new ResizeObserver");
    const obs2 = f.observers[1];
    assert.equal(obs2.disconnected, false, "obs2 is active for new pane");
    assert.equal(obs2.observed.has(second.bar), true, "obs2 observes new pane bar");
    assert.equal(f.window.morrowCompactMail.panelStats().detached, 0, "pane switch leaves 0 detached panels");

    const overflow2 = second.bar.querySelector("#compact-reader-more .compact-reader-secondary");
    const forward2 = second.bar.querySelector('[data-action="forward"]');
    second.setWidth(320);
    assert.equal(f.triggerResize(second.bar), 1, "new pane resize triggers layout()");
    assert.equal(forward2.parentNode, overflow2, "new pane folds forward into overflow at 320px");

    // 6. Mounting a pane with no .reader-actions must disconnect previous observer AND clean readerPanels (0 detached)
    second.pane.remove();
    const emptyPane = f.document.createElement("section");
    f.document.body.appendChild(emptyPane);
    f.window.morrowCompactMail.mountReader(emptyPane);
    assert.equal(obs2.disconnected, true, "mounting pane without .reader-actions disconnects previous observer");
    assert.equal(f.observers.length, 2, "empty pane does not allocate a new observer");
    assert.equal(f.window.morrowCompactMail.panelStats().detached, 0, "empty pane cleanup leaves 0 detached panels");

    // 7. Static CSS & JS & feature catalog parity checks
    const compactJs = fs.readFileSync(compactMailPath, "utf8");
    const compactCss = fs.readFileSync(compactCssPath, "utf8");
    assert.equal(compactJs.includes("innerHTML"), false, "compact-mail.js must never use innerHTML");
    assert.equal(/transition\s*:\s*all\b/i.test(compactCss), false, "compact-mail.css must never use transition: all");
    assert.match(compactCss, /:root\[data-theme="dark"\]\s+\.compact-menu\b/, "compact-mail.css must define dark-mode elevation for .compact-menu");
    assert.match(compactCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)/, "compact-mail.css must guard prefers-reduced-motion");
    assert.match(compactCss, /:root\[data-reduced-motion="1"\]/, "compact-mail.css must align :root[data-reduced-motion=\"1\"] parity");

    const rendererFeature = JSON.parse(fs.readFileSync(rendererFeaturePath, "utf8"));
    const bootFeature = JSON.parse(fs.readFileSync(bootFeaturePath, "utf8"));
    assert.deepStrictEqual(
      [rendererFeature.id, rendererFeature.title, rendererFeature.category, rendererFeature.blurb],
      bootFeature,
      "900-compact-mail-controls.json must match between renderer/features and scripts/check-boot-path/features",
    );

    console.log("PASS: W12-FE-1 + SLICE-UX-1 compact-mail observer retention, badges, focus trap, overflow summary & dark-mode parity verified");
  } finally {
    f.close();
  }
}

runChecks();
