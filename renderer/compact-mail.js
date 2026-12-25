"use strict";

(() => {
  const focusable = "button:not(:disabled), select:not(:disabled), input:not(:disabled), summary, [tabindex='0']";
  const available = element => element && !element.closest("[hidden]") && element.getClientRects().length > 0;
  let inbox, readerObserver, readerLayoutFrame = 0, outsidePointerBound = false, resizeFrame = 0;
  let readerPanels = [];
  const managedPanels = new Set();

  function pruneManagedPanels() {
    for (const entry of managedPanels) {
      if (entry.trigger.isConnected) continue;
      entry.close(false);
      managedPanels.delete(entry);
    }
  }

  function closePopovers(except = null) {
    pruneManagedPanels();
    if (!HTMLElement.prototype.hidePopover) return;
    for (const node of document.querySelectorAll(".compact-menu:popover-open")) {
      if (node !== except) node.hidePopover();
    }
  }

  function bindOutsidePointer() {
    if (outsidePointerBound) return;
    outsidePointerBound = true;
    document.addEventListener("pointerdown", event => {
      const target = event.target;
      const path = typeof event.composedPath === "function" ? event.composedPath() : [];
      for (const entry of managedPanels) {
        if (!entry.trigger.isConnected) {
          entry.close(false);
          managedPanels.delete(entry);
          continue;
        }
        if (!entry.opened()) continue;
        const inPopup = entry.popup.contains(target) || path.includes(entry.popup);
        const inTrigger = entry.trigger.contains(target) || path.includes(entry.trigger);
        if (!inPopup && !inTrigger) entry.close(false);
      }
    }, true);
    const syncOpenPanelsOnResize = () => {
      for (const entry of managedPanels) {
        if (!entry.trigger.isConnected) {
          entry.close(false);
          managedPanels.delete(entry);
          continue;
        }
        if (!entry.opened()) continue;
        if (!available(entry.trigger)) entry.close(false);
        else entry.position();
      }
    };
    window.addEventListener("resize", () => {
      if (typeof requestAnimationFrame !== "function") {
        syncOpenPanelsOnResize();
        return;
      }
      if (resizeFrame) return;
      resizeFrame = requestAnimationFrame(() => {
        resizeFrame = 0;
        syncOpenPanelsOnResize();
      });
    });
  }

  function iconSvg(shapes, size = 14, meta = null) {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", String(size));
    svg.setAttribute("height", String(size));
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    if (meta?.icon) svg.setAttribute("class", `ico ico-${meta.icon}`);
    if (meta?.wrap) {
      const group = document.createElementNS("http://www.w3.org/2000/svg", "g");
      group.setAttribute("class", `ico-p ${meta.wrap}`);
      for (const [tag, attrs] of shapes) {
        const el = document.createElementNS("http://www.w3.org/2000/svg", tag);
        for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
        group.appendChild(el);
      }
      svg.appendChild(group);
      return svg;
    }
    shapes.forEach(([tag, attrs], index) => {
      const el = document.createElementNS("http://www.w3.org/2000/svg", tag);
      for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
      if (meta?.parts?.[index]) el.setAttribute("class", `ico-p ${meta.parts[index]}`);
      svg.appendChild(el);
    });
    return svg;
  }

  function button(label, id, shapes = null, meta = null) {
    const node = document.createElement("button");
    node.type = "button";
    node.className = "ghost compact-trigger";
    if (shapes) {
      node.classList.add("icon-label");
      node.setAttribute("aria-label", label);
      node.title = label;
      const span = document.createElement("span");
      span.className = "compact-btn-label";
      span.textContent = label;
      node.append(iconSvg(shapes, 14, meta), span);
    } else {
      node.textContent = label;
    }
    if (id) node.id = id;
    return node;
  }

  function panel(id, label, actionKeys = false, shapes = null, meta = null) {
    const trigger = button(label, id + "-open", shapes, meta);
    const popup = document.createElement("div");
    popup.id = id;
    popup.className = "compact-menu";
    popup.setAttribute("popover", "manual");
    popup.setAttribute("role", "group");
    popup.setAttribute("aria-labelledby", trigger.id);
    trigger.setAttribute("aria-controls", popup.id);
    trigger.setAttribute("aria-expanded", "false");
    trigger.setAttribute("popovertarget", popup.id);
    popup.compactOpener = trigger;

    const opened = () => popup.matches(":popover-open");
    function ensureSummaryFocus() {
      for (const summary of popup.querySelectorAll("summary")) summary.tabIndex = 0;
    }
    function position() {
      const anchor = trigger.getBoundingClientRect();
      const width = popup.offsetWidth;
      popup.style.left = Math.max(8, Math.min(anchor.left, innerWidth - width - 8)) + "px";
      const height = popup.offsetHeight;
      const below = anchor.bottom + 4;
      const above = anchor.top - height - 4;
      const top = below + height <= innerHeight - 8
        ? below
        : (above >= 8 ? above : Math.max(8, innerHeight - anchor.bottom > anchor.top ? Math.min(below, innerHeight - height - 8) : above));
      popup.style.top = top + "px";
    }
    function focusFirst() {
      (popup.querySelector("[autofocus]") || [...popup.querySelectorAll(focusable)].find(available))?.focus();
    }
    function close(restore = false) {
      if (opened()) popup.hidePopover();
      if (restore && available(trigger)) trigger.focus({ preventScroll: true });
    }
    const entry = { trigger, popup, opened, close, position };
    for (const existing of managedPanels) {
      if (existing.popup.id === id) {
        existing.close(false);
        managedPanels.delete(existing);
      }
    }
    managedPanels.add(entry);
    bindOutsidePointer();
    popup.addEventListener("toggle", () => {
      trigger.setAttribute("aria-expanded", String(opened()));
      if (!opened()) return;
      closePopovers(popup);
      ensureSummaryFocus();
      position();
      window.morrowMotion?.menuIn?.(popup, "top");
      focusFirst();
    });
    popup.addEventListener("toggle", event => {
      if (event.target !== popup && opened()) position();
    }, true);
    const onFocusOut = event => {
      if (!opened()) return;
      const next = event.relatedTarget;
      if (!next) return;
      if (!popup.contains(next) && !trigger.contains(next)) close(false);
    };
    popup.addEventListener("focusout", onFocusOut);
    trigger.addEventListener("focusout", onFocusOut);
    trigger.addEventListener("keydown", event => {
      if (event.key !== "ArrowDown") return;
      event.preventDefault();
      if (!opened()) trigger.click();
      else focusFirst();
    });
    popup.addEventListener("keydown", event => {
      if (event.key === "Escape" && !event.isComposing && event.keyCode !== 229 && !event.defaultPrevented) {
        event.preventDefault();
        event.stopPropagation();
        close(true);
        return;
      }
      if (!actionKeys || event.target.matches("input, select, textarea")) return;
      if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
        const actions = [...popup.querySelectorAll(focusable)].filter(available);
        if (!actions.length) return;
        event.preventDefault();
        const index = actions.indexOf(document.activeElement);
        const next = event.key === "Home" ? 0 : event.key === "End" ? actions.length - 1
          : (index + (event.key === "ArrowUp" ? -1 : 1) + actions.length) % actions.length;
        actions[next].focus();
      }
      if (event.key !== "Tab") event.stopPropagation();
    });
    if (actionKeys) {
      let pendingAction = null;
      popup.addEventListener("click", event => {
        const action = event.target.closest("button");
        pendingAction = action && !action.disabled ? action : null;
      }, true);
      popup.addEventListener("click", event => {
        const action = event.target.closest("button");
        if (!action || (action.disabled && action !== pendingAction)) return;
        pendingAction = null;
        const focus = document.activeElement;
        close(popup.contains(focus) || focus === document.body);
      });
    }
    return entry;
  }

  function mountInbox() {
    if (inbox || !HTMLElement.prototype.showPopover) return;
    pruneManagedPanels();
    const get = id => document.getElementById(id);
    const quick = get("list-filter");
    const row = quick?.parentElement;
    const form = get("search-form");
    if (!row || !form) return;

    const filters = panel("compact-filters", "Filters", false, [["polygon", { points: "22 3 2 3 10 12.46 10 19 14 21 14 12.46 22 3" }]], { icon: "filter", parts: ["ico-funnel"] });
    const search = panel("compact-search", "Search mail", false, [["circle", { cx: "11", cy: "11", r: "8" }], ["path", { d: "m21 21-4.3-4.3" }]], { icon: "search", wrap: "ico-lens" });
    const searchInput = get("search-query");
    searchInput.setAttribute("autofocus", "");
    const recipient = get("recipient-filter");
    const searchDates = get("search-dates");
    const scope = get("search-scope");
    for (const details of [recipient, scope]) details.open = true;
    const filtersActions = document.createElement("div");
    filtersActions.className = "compact-filter-options";
    filtersActions.append(get("list-to-me"), get("list-has-files"));
    filters.popup.append(filtersActions, recipient);
    const submit = button("Search");
    submit.type = "submit";
    submit.classList.add("primary");
    form.append(submit);
    get("list-coverage").after(get("retrieval-status"), get("retrieval-cancel-reveal"));
    search.popup.append(form, scope, searchDates);
    for (const summary of [...filters.popup.querySelectorAll("summary"), ...search.popup.querySelectorAll("summary")]) {
      summary.tabIndex = 0;
    }
    const conditions = document.createElement("div");
    conditions.className = "compact-conditions";
    conditions.setAttribute("aria-label", "Active list filters");
    conditions.hidden = true;
    const chip = get("filter-chip");
    const active = [
      ["recipient", () => get("recipient-filter-clear").click()],
      ["files", () => get("list-has-files").click()],
      ["to-me", () => get("list-to-me").click()],
    ].map(([key, clear]) => {
      const node = button("", "compact-clear-" + key);
      node.hidden = true;
      node.addEventListener("click", () => { clear(); quick.focus(); });
      return node;
    });
    chip.addEventListener("click", () => quick.focus());
    conditions.append(chip, ...active);
    row.append(filters.trigger, search.trigger);
    (row.closest(".list-tools") || row).after(conditions, filters.popup, search.popup);

    let submitted = false;
    document.addEventListener("submit", event => {
      if (!event.defaultPrevented) return;
      if (event.target.id === "recipient-filter-form" && !get("recipient-filter-error").textContent) filters.close(true);
    });
    // Arm before the form handler can finish a synchronous validation path.
    const recordSubmit = () => { submitted = search.opened(); };
    form.addEventListener("submit", recordSubmit, true);
    get("saved-search-run").addEventListener("click", recordSubmit, true);
    get("saved-search").addEventListener("keydown", event => { if (event.key === "Enter") recordSubmit(); }, true);
    inbox = { search, searchInput, submitted: () => submitted, resetSubmit: () => { submitted = false; },
      conditions, chip, active, quick };
  }

  function paintInbox({ recipient, files, toMe }) {
    if (!inbox) return;
    const labels = [recipient, files ? "Has files" : "", toMe ? "To Me" : ""];
    for (const [index, chip] of inbox.active.entries()) {
      chip.hidden = !labels[index];
      chip.textContent = labels[index] ? labels[index] + " ×" : "";
      if (labels[index]) chip.setAttribute("aria-label", "Clear " + labels[index] + " filter");
    }
    inbox.conditions.hidden = inbox.chip.hidden && !labels.some(Boolean);
    const placeholders = { "Filter downloaded view": "Filter this list…", "Filter returned results": "Filter results…",
      "Filter drafts by To or text": "Filter drafts…", "Filter loaded Outbox": "Filter Outbox…" };
    inbox.quick.placeholder = placeholders[inbox.quick.placeholder] || inbox.quick.placeholder;
  }

  function openSearch() {
    if (!inbox) return;
    const { search, searchInput } = inbox;
    if (!search.opened()) search.trigger.click();
    searchInput.focus();
  }

  function searchFinished() {
    if (!inbox?.submitted()) return;
    inbox.resetSubmit();
    inbox.search.close(true);
  }

  function focusTarget(element) {
    const popup = element?.closest?.(".compact-menu");
    return popup && !popup.matches(":popover-open") ? popup.compactOpener : element;
  }

  function mountReader(pane) {
    if (!HTMLElement.prototype.showPopover) return;
    const bar = pane?.querySelector(":scope > .reader-actions");
    if (bar?.classList.contains("compact-reader")) return;
    if (readerLayoutFrame && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(readerLayoutFrame);
      readerLayoutFrame = 0;
    }
    readerObserver?.disconnect();
    readerObserver = null;
    if (!bar) return;
    for (const previous of readerPanels) {
      previous.close(false);
      managedPanels.delete(previous);
    }
    readerPanels = [];
    pruneManagedPanels();
    const find = action => bar.querySelector('[data-action="' + action + '"]');
    const historyNav = bar.querySelector(".reader-history-nav");
    const resumeDraft = find("resume-draft");
    const reply = find("reply"), replyAll = find("reply-all"), forward = find("forward");
    const archive = find("archive"), move = find("move"), trash = find("trash"), close = find("close-reader");
    const summary = bar.querySelector(".reader-summary-actions");
    const view = panel("compact-reader-view", "View", true);
    const more = panel("compact-reader-more", "More", true);
    readerPanels = [view, more];
    if (summary) {
      more.popup.append(...[...summary.children].filter(node => ["summary", "retry-body"].includes(node.dataset.action)));
      view.popup.append(summary);
    }
    for (const node of [find("timeline"), find("open-in-new-window"), find("reader-conversation-files")]) {
      if (node) view.popup.append(node);
    }
    for (const node of [historyNav, resumeDraft, reply, replyAll, forward, archive, move, trash, close]) node?.remove();
    const actions = [...bar.children];
    more.popup.append(...actions);
    if (trash) {
      const danger = document.createElement("div");
      danger.className = "compact-delete";
      danger.append(trash);
      more.popup.append(danger);
    }
    const space = document.createElement("span");
    space.className = "compact-reader-space";
    const secondary = document.createElement("div");
    secondary.className = "compact-reader-secondary";
    const overflow = document.createElement("div");
    overflow.className = "compact-reader-secondary";
    more.popup.prepend(overflow);
    if (historyNav) bar.append(historyNav);
    if (resumeDraft) {
      resumeDraft.classList.add("compact-trigger");
      bar.append(resumeDraft);
    }
    if (reply) bar.append(reply);
    if (replyAll) bar.append(replyAll);
    bar.append(secondary, space, view.trigger, view.popup, more.trigger, more.popup);
    if (close) bar.append(close);
    bar.classList.add("compact-reader");
    bar.setAttribute("role", "group");
    bar.setAttribute("aria-label", "Message actions");
    let lastLayoutWidth = -1;
    function layout(force = false) {
      if (!bar.isConnected) {
        if (readerLayoutFrame && typeof cancelAnimationFrame === "function") {
          cancelAnimationFrame(readerLayoutFrame);
          readerLayoutFrame = 0;
        }
        observer.disconnect();
        if (readerObserver === observer) readerObserver = null;
        return;
      }
      const width = bar.clientWidth;
      if (!force && width === lastLayoutWidth) return;
      lastLayoutWidth = width;
      bar.classList.remove("compact-reader-wrap");
      const place = (action, target) => {
        if (!action || action.parentNode === target) return;
        if (document.activeElement === action && target === overflow && !more.opened()) more.trigger.focus();
        target.append(action);
      };
      for (const [action, minimum] of [[forward, 375], [archive, 520], [move, 520]]) {
        place(action, width < minimum ? overflow : secondary);
      }
      for (const action of [move, archive, forward]) {
        if (bar.scrollWidth <= width) break;
        if (action?.parentNode === secondary) place(action, overflow);
      }
      bar.classList.toggle("compact-reader-wrap", bar.scrollWidth > width);
    }
    function scheduleLayout() {
      if (!bar.isConnected) {
        layout(true);
        return;
      }
      if (bar.clientWidth === lastLayoutWidth) return;
      if (typeof requestAnimationFrame !== "function") {
        layout();
        return;
      }
      if (readerLayoutFrame) return;
      readerLayoutFrame = requestAnimationFrame(() => {
        readerLayoutFrame = 0;
        layout();
      });
    }
    const observer = new ResizeObserver(scheduleLayout);
    readerObserver = observer;
    layout(true);
    observer.observe(bar);
  }

  function panelStats() {
    let detached = 0;
    for (const entry of managedPanels) {
      if (!entry.trigger.isConnected) detached += 1;
    }
    return { total: managedPanels.size, detached };
  }

  const hasOpenPanel = () => !!HTMLElement.prototype.showPopover && !!document.querySelector(".compact-menu:popover-open");
  window.morrowCompactMail = { mountInbox, paintInbox, openSearch, searchFinished, focusTarget, mountReader, hasOpenPanel, closePanels: closePopovers, panelStats };
})();
