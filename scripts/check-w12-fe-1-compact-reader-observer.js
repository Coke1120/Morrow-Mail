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

function createReaderPane(document, initialWidth = 640, { withViewToggles = false, getScrollWidth = null } = {}) {
  const pane = document.createElement("section");
  const bar = document.createElement("div");
  bar.className = "reader-actions";

  let width = initialWidth;
  Object.defineProperty(bar, "clientWidth", {
    get: () => width,
    configurable: true,
  });
  Object.defineProperty(bar, "scrollWidth", {
    get: () => (typeof getScrollWidth === "function" ? getScrollWidth(bar, width) : width),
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
    const summaryBtn = document.createElement("button");
    summaryBtn.type = "button";
    summaryBtn.className = "ghost";
    summaryBtn.dataset.action = "summary";
    summaryBtn.textContent = "Summary";
    const retryBtn = document.createElement("button");
    retryBtn.type = "button";
    retryBtn.className = "ghost";
    retryBtn.dataset.action = "retry-body";
    retryBtn.textContent = "Reload message";
    summaryActions.append(summaryBtn, retryBtn);
    bar.appendChild(summaryActions);
  }

  const labels = {
    reply: "Reply",
    "reply-all": "Reply All",
    suggest: "Suggest",
    forward: "Forward",
    archive: "Archive",
    move: "Move",
    "mark-spam": "Mark as spam",
    "export-local": "Save EML",
    trash: "Delete",
    "close-reader": "Close",
  };
  for (const action of ["reply", "reply-all", "suggest", "forward", "archive", "move", "mark-spam", "export-local", "trash", "close-reader"]) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.dataset.action = action;
    btn.textContent = labels[action];
    bar.appendChild(btn);
  }
  const starGroup = document.createElement("div");
  starGroup.className = "reader-star-group";
  const starBtn = document.createElement("button");
  starBtn.type = "button";
  starBtn.dataset.action = "star";
  starBtn.textContent = "Star";
  const translateWrap = document.createElement("div");
  translateWrap.className = "translate";
  const translateBtn = document.createElement("button");
  translateBtn.type = "button";
  translateBtn.dataset.action = "translate";
  translateBtn.textContent = "Translate";
  translateWrap.appendChild(translateBtn);
  starGroup.append(starBtn, translateWrap);
  bar.appendChild(starGroup);
  const snoozeSel = document.createElement("select");
  snoozeSel.dataset.action = "snooze";
  snoozeSel.setAttribute("aria-label", "Snooze");
  bar.appendChild(snoozeSel);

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
    const trash1 = first.bar.querySelector('[data-action="trash"]');
    const move1 = first.bar.querySelector('[data-action="move"]');

    assert.equal(forward1.parentNode, secondary1, "at 640px forward starts in secondary bar");
    assert.equal(archive1.parentNode, secondary1, "at 640px archive starts in secondary bar");
    assert.equal(trash1.parentNode, secondary1, "at 640px Delete/trash stays unburied in secondary bar");
    assert.equal(first.bar.classList.contains("compact-reader-icon-only"), false, "at 640px full labels are shown");
    assert.equal(overflow1.hidden, true, "at 640px overflow container is hidden when empty");
    assert.equal(moreTrigger1.getAttribute("aria-label"), "More", "at 640px More has baseline aria-label");
    assert.equal(moreTrigger1.title, "More", "at 640px More has baseline title");
    assert.equal(moreTrigger1.getAttribute("data-overflow-count"), null, "at 640px More has no overflow count");

    // Verify sectioned More menu: AI, Organize, Advanced
    const aiSec = morePopup1.querySelector('[data-section="ai"]');
    const orgSec = morePopup1.querySelector('[data-section="organize"]');
    const advSec = morePopup1.querySelector('[data-section="advanced"]');
    assert.ok(aiSec && aiSec.querySelector('[data-action="summary"]') && aiSec.querySelector('[data-action="translate"]') && aiSec.querySelector('[data-action="suggest"]'), "AI section groups Summary, Translate, Suggest");
    assert.ok(orgSec && orgSec.querySelector('[data-action="star"]') && orgSec.querySelector('[data-action="snooze"]') && orgSec.querySelector('[data-action="mark-spam"]') && orgSec.contains(move1), "Organize section groups Star, Snooze, Spam, Move");
    assert.ok(advSec && advSec.querySelector('[data-action="export-local"]') && advSec.querySelector('[data-action="retry-body"]'), "Advanced section groups Save EML and Reload");
    assert.equal(morePopup1.contains(trash1), false, "Delete must not be buried in More");

    // Re-entrant mountReader(pane) on already-mounted .compact-reader
    f.window.morrowCompactMail.mountReader(first.pane);
    assert.equal(f.observers.length, 1, "re-entry must not allocate a duplicate observer");
    assert.equal(obs1.disconnected, false, "re-entry must NOT disconnect active ResizeObserver");
    assert.equal(obs1.observed.has(first.bar), true, "obs1 must remain observing first bar after re-entry");

    // Resize to 500px and 436px (1280x800 MacBook reader width): icon-only mode keeps Forward, Archive & Delete 1-click visible
    first.setWidth(500);
    assert.equal(f.triggerResize(first.bar), 1, "resize callback fires at 500px");
    assert.equal(first.bar.classList.contains("compact-reader-icon-only"), true, "at 500px (420-620px) switches to icon-only buttons");
    assert.equal(forward1.parentNode, secondary1, "at 500px forward stays in secondary bar");
    assert.equal(archive1.parentNode, secondary1, "at 500px archive stays in secondary bar");
    assert.equal(trash1.parentNode, secondary1, "at 500px Delete stays in secondary bar");
    assert.equal(moreTrigger1.getAttribute("data-overflow-count"), null, "at 500px no core triage action overflows");

    first.setWidth(436);
    assert.equal(f.triggerResize(first.bar), 1, "resize callback fires at 436px");
    assert.equal(first.bar.classList.contains("compact-reader-icon-only"), true, "at 436px stays in icon-only mode");
    assert.equal(forward1.parentNode, secondary1, "at 436px forward stays visible");
    assert.equal(archive1.parentNode, secondary1, "at 436px archive stays visible");
    assert.equal(trash1.parentNode, secondary1, "at 436px Delete stays visible");

    // Resize to ultra-narrow (<220px) and verify layout() still fires and folds forward/archive into overflow while Delete stays visible
    first.setWidth(210);
    const firedNarrow = f.triggerResize(first.bar);
    assert.equal(firedNarrow, 1, "resize callback must still fire after re-entrant mountReader");
    assert.equal(forward1.parentNode, overflow1, "at 210px (<250px) forward folds into overflow");
    assert.equal(archive1.parentNode, overflow1, "at 210px (<220px) archive folds into overflow");
    assert.equal(trash1.parentNode, secondary1, "at 210px Delete stays visible in bar when scrollWidth fits");
    assert.equal(overflow1.hidden, false, "overflow container unhides when actions move to More");
    assert.equal(moreTrigger1.getAttribute("data-overflow-count"), "2", "at 210px overflow count is 2");
    assert.equal(moreTrigger1.getAttribute("aria-label"), "More (2 moved: Forward, Archive)", "at 210px More lists moved actions");
    assert.equal(moreTrigger1.title, "More (2 moved: Forward, Archive)", "at 210px More title lists moved actions");

    // Resize back to wide (640px) and verify actions unfold back in canonical order (Forward, Archive, Delete) and More resets
    first.setWidth(640);
    const firedWide = f.triggerResize(first.bar);
    assert.equal(firedWide, 1, "resize callback must fire when expanding back to 640px");
    assert.equal(first.bar.classList.contains("compact-reader-icon-only"), false, "at 640px icon-only mode turns off");
    assert.equal(forward1.parentNode, secondary1, "at 640px forward unfolds back to secondary bar");
    assert.equal(archive1.parentNode, secondary1, "at 640px archive unfolds back to secondary bar");
    assert.equal(trash1.parentNode, secondary1, "at 640px Delete remains in secondary bar");
    assert.deepEqual([...secondary1.children].map(n => n.dataset.action), ["forward", "archive", "trash"], "unfolding restores canonical Forward, Archive, Delete order");
    assert.equal(overflow1.hidden, true, "unfolding re-hides empty overflow container");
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

    // P2-1: popup itself focused (tabindex="-1") must trap Shift+Tab and Tab without escaping
    morePopup1.tabIndex = -1;
    morePopup1.focus();
    assert.equal(f.document.activeElement, morePopup1, "popup container can receive programmatic focus");
    const popupShiftTab = new f.window.KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true });
    morePopup1.dispatchEvent(popupShiftTab);
    assert.equal(popupShiftTab.defaultPrevented, true, "Shift+Tab on focused popup container prevents escape");
    assert.equal(f.document.activeElement, lastItem, "Shift+Tab on focused popup wraps to last focusable item");

    morePopup1.focus();
    const popupTab = new f.window.KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    morePopup1.dispatchEvent(popupTab);
    assert.equal(popupTab.defaultPrevented, true, "Tab on focused popup container prevents escape");
    assert.equal(f.document.activeElement, firstItem, "Tab on focused popup wraps to first focusable item");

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

    // 4. Inbox Filters trigger pill active badge synchronization, collapsed default <details>, and unified chip styling
    const inboxEls = createInboxToolbar(f.document);
    f.window.morrowCompactMail.mountInbox();
    assert.equal(f.document.getElementById("recipient-filter").open, false, "Filter by recipient <details> starts collapsed by default");
    assert.equal(f.document.getElementById("search-scope").open, false, "Search scope <details> starts collapsed by default");
    const filtersTrigger = f.document.getElementById("compact-filters-open");
    assert.equal(filtersTrigger.textContent, "Filters", "Filters starts clean");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters");
    assert.equal(filtersTrigger.getAttribute("data-active-count"), null);

    f.window.morrowCompactMail.paintInbox({ recipient: "", files: true, toMe: false });
    assert.equal(filtersTrigger.textContent, "Filters · 1", "Filters badge updates 0 -> 1");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters (1 active)");
    assert.equal(filtersTrigger.getAttribute("data-active-count"), "1");
    assert.equal(filtersTrigger.classList.contains("is-active-filter"), true);
    assert.equal(inboxEls.hasFiles.textContent, "Has files ×", "active Has files chip shows unified ×");
    assert.equal(inboxEls.hasFiles.classList.contains("is-active-chip"), true);
    assert.equal(inboxEls.toMe.textContent, "To Me", "inactive To Me chip shows clean label");
    assert.equal(inboxEls.toMe.classList.contains("is-active-chip"), false);

    f.window.morrowCompactMail.paintInbox({ recipient: "To: billing@example.invalid", files: true, toMe: false });
    assert.equal(filtersTrigger.textContent, "Filters · 2", "Filters badge updates 1 -> 2");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters (2 active)");
    assert.equal(filtersTrigger.getAttribute("data-active-count"), "2");

    f.window.morrowCompactMail.paintInbox({ recipient: "To: billing@example.invalid", files: true, toMe: true });
    assert.equal(filtersTrigger.textContent, "Filters · 3", "Filters badge updates 2 -> 3");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters (3 active)");
    assert.equal(inboxEls.toMe.textContent, "To Me ×", "active To Me chip matches Has files × styling");
    assert.equal(inboxEls.toMe.classList.contains("is-active-chip"), true);

    f.window.morrowCompactMail.paintInbox({ recipient: "", files: false, toMe: false });
    assert.equal(filtersTrigger.textContent, "Filters", "Filters badge resets 3 -> 0");
    assert.equal(filtersTrigger.getAttribute("aria-label"), "Filters");
    assert.equal(filtersTrigger.getAttribute("data-active-count"), null);
    assert.equal(filtersTrigger.classList.contains("is-active-filter"), false);
    assert.equal(inboxEls.hasFiles.textContent, "Has files");
    assert.equal(inboxEls.toMe.textContent, "To Me");
    assert.equal(inboxEls.hasFiles.classList.contains("is-active-chip"), false);
    assert.equal(inboxEls.toMe.classList.contains("is-active-chip"), false);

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
    second.setWidth(210);
    assert.equal(f.triggerResize(second.bar), 1, "new pane resize triggers layout()");
    assert.equal(forward2.parentNode, overflow2, "new pane folds forward into overflow at 210px");

    // 6. Mounting a pane with no .reader-actions must disconnect previous observer AND clean readerPanels (0 detached)
    second.pane.remove();
    const emptyPane = f.document.createElement("section");
    f.document.body.appendChild(emptyPane);
    f.window.morrowCompactMail.mountReader(emptyPane);
    assert.equal(obs2.disconnected, true, "mounting pane without .reader-actions disconnects previous observer");
    assert.equal(f.observers.length, 2, "empty pane does not allocate a new observer");
    assert.equal(f.window.morrowCompactMail.panelStats().detached, 0, "empty pane cleanup leaves 0 detached panels");

    // 6b. P2-2: inClosedDetails must exclude nested <details><summary> inside a closed outer <details>
    const searchScope = f.document.getElementById("search-scope");
    const scopeFiltersPopup = f.document.getElementById("compact-filters");
    const scopeFiltersTrigger = f.document.getElementById("compact-filters-open");
    const nestedDetails = f.document.createElement("details");
    const nestedSummary = f.document.createElement("summary");
    nestedSummary.textContent = "Nested scope options";
    nestedSummary.tabIndex = 0;
    const nestedBtn = f.document.createElement("button");
    nestedBtn.type = "button";
    nestedBtn.textContent = "Nested action";
    nestedDetails.append(nestedSummary, nestedBtn);
    searchScope.appendChild(nestedDetails);
    searchScope.open = false;
    scopeFiltersPopup.showPopover();
    const datesSummary = f.document.querySelector("#search-dates > summary");
    const firstFilterFocus = f.document.querySelector("#compact-filters button:not([hidden]), #compact-filters summary");
    datesSummary.focus();
    const filterTabWrap = new f.window.KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true });
    datesSummary.dispatchEvent(filterTabWrap);
    assert.equal(filterTabWrap.defaultPrevented, true, "Tab from last visible filters popover control wraps");
    assert.equal(f.document.activeElement, firstFilterFocus, "nested <summary> inside closed #search-scope is excluded from focus cycle");
    scopeFiltersPopup.hidePopover();
    scopeFiltersTrigger.blur();

    // 6c. P1-2: syncViewBadge() 0 -> 1 -> 0 must call layout(true) at narrow width (395px) without ResizeObserver
    const narrow = createReaderPane(f.document, 395, {
      withViewToggles: true,
      getScrollWidth: (bar, w) => {
        const sec = bar.querySelector(":scope > .compact-reader-secondary");
        const fwd = bar.querySelector('[data-action="forward"]');
        const viewBtn = bar.querySelector("#compact-reader-view-open");
        if (fwd && sec && fwd.parentNode === sec && viewBtn?.classList.contains("is-active-filter")) {
          return w + 19;
        }
        return w;
      },
    });
    f.window.morrowCompactMail.mountReader(narrow.pane);
    const narrowSec = narrow.bar.querySelector(":scope > .compact-reader-secondary");
    const narrowOverflow = narrow.bar.querySelector("#compact-reader-more .compact-reader-secondary");
    const narrowFwd = narrow.bar.querySelector('[data-action="forward"]');
    const narrowMore = narrow.bar.querySelector("#compact-reader-more-open");
    const narrowContrast = narrow.bar.querySelector("#compact-reader-view button.reader-contrast");

    assert.equal(narrowFwd.parentNode, narrowSec, "at 395px with 0 active view controls, Forward stays in secondary bar");
    assert.equal(narrowMore.getAttribute("data-overflow-count"), null, "at 395px baseline overflow count is null");
    assert.equal(narrow.bar.scrollWidth <= narrow.bar.clientWidth, true, "baseline 395px bar has zero overflow");

    narrowContrast.click();
    assert.equal(narrowFwd.parentNode, narrowOverflow, "View 0 -> 1 badge widening forces layout(true) and folds Forward into More");
    assert.equal(narrow.bar.scrollWidth <= narrow.bar.clientWidth, true, "after folding Forward, 395px bar has zero overflow");
    assert.equal(narrowMore.getAttribute("data-overflow-count"), "1", "More overflow count updates null -> 1");
    assert.equal(narrowMore.getAttribute("aria-label"), "More (1 moved: Forward)", "More summary includes Forward");

    narrowContrast.click();
    assert.equal(narrowFwd.parentNode, narrowSec, "View 1 -> 0 badge removal restores Forward back to secondary bar");
    assert.equal(narrow.bar.scrollWidth <= narrow.bar.clientWidth, true, "restored 395px bar has zero overflow");
    assert.equal(narrowMore.getAttribute("data-overflow-count"), null, "More overflow count restores 1 -> null");
    assert.equal(narrowMore.getAttribute("aria-label"), "More", "More summary restores baseline label");
    narrow.pane.remove();

    // 7. Static CSS & JS & feature catalog parity checks
    const compactJs = fs.readFileSync(compactMailPath, "utf8");
    const compactCss = fs.readFileSync(compactCssPath, "utf8");
    assert.equal(compactJs.includes("innerHTML"), false, "compact-mail.js must never use innerHTML");
    assert.equal(/transition\s*:\s*all\b/i.test(compactCss), false, "compact-mail.css must never use transition: all");
    assert.match(compactCss, /:root\[data-theme="dark"\]\s+\.compact-menu\b/, "compact-mail.css must define dark-mode elevation for .compact-menu");
    assert.match(compactCss, /@media\s*\(prefers-reduced-motion:\s*reduce\)/, "compact-mail.css must guard prefers-reduced-motion");
    assert.match(compactCss, /:root\[data-reduced-motion="1"\]/, "compact-mail.css must align :root[data-reduced-motion=\"1\"] parity");
    assert.match(compactCss, /\.compact-trigger\s*\{[^}]*display:\s*inline-flex;[^}]*align-items:\s*center;/s, "compact-trigger must declare display: inline-flex and align-items: center");
    assert.match(compactCss, /#reader\s+\.compact-trigger\.is-active-filter:not\(:disabled\):not\(\[aria-disabled="true"\]\)\s*\{[^}]*background-color:[^}]*border:\s*1px\s+solid\b[^}]*color:/s, "#reader active-filter trigger must override #reader button.ghost with explicit 1px border, background, and color");
    assert.match(compactCss, /:root\[data-theme="dark"\]\s+#reader\s+\.compact-trigger\.is-active-filter:not\(:disabled\):not\(\[aria-disabled="true"\]\)\s*\{[^}]*background-color:[^}]*border:\s*1px\s+solid\b[^}]*color:/s, "dark mode #reader active-filter trigger must override #reader button.ghost");
    assert.match(compactCss, /#reader\s+\.compact-trigger\[aria-expanded="true"\]:not\(:disabled\):not\(\[aria-disabled="true"\]\)\s*\{[^}]*border:\s*1px\s+solid\b/s, "#reader expanded trigger must declare explicit 1px border over #reader button.ghost");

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
