"use strict";

(() => {
  const focusable = "a[href], button:not(:disabled), select:not(:disabled), input:not(:disabled), textarea:not(:disabled), summary, [tabindex='0']";
  function inClosedDetails(element) {
    if (!element) return false;
    let parent = element.parentElement;
    if (element.tagName === "SUMMARY" && parent?.tagName === "DETAILS") {
      parent = parent.parentElement;
    }
    for (; parent; parent = parent.parentElement) {
      if (parent.tagName === "DETAILS" && !parent.open) return true;
    }
    return false;
  }
  const available = element => element
    && !element.hidden
    && !(element.tagName === "INPUT" && element.type === "hidden")
    && !element.closest?.("[hidden]")
    && !inClosedDetails(element)
    && element.getClientRects().length > 0;
  let inbox, readerObserver, readerViewObserver = null, readerLayoutFrame = 0, outsidePointerBound = false, resizeFrame = 0;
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
    if (!shapes) {
      trigger.textContent = "";
      const textSpan = document.createElement("span");
      textSpan.className = "compact-btn-label";
      textSpan.textContent = label;
      trigger.append(textSpan);
      trigger.setAttribute("aria-label", label);
      trigger.title = label;
    }
    const badgeSep = document.createElement("span");
    badgeSep.className = "compact-badge-sep";
    badgeSep.setAttribute("aria-hidden", "true");
    badgeSep.hidden = true;
    const badge = document.createElement("span");
    badge.className = "compact-badge";
    badge.setAttribute("aria-hidden", "true");
    badge.hidden = true;
    trigger.append(badgeSep, badge);

    function setBadge(count, detail = "") {
      const n = Number(count) || 0;
      if (n > 0) {
        badgeSep.textContent = " · ";
        badgeSep.hidden = false;
        badge.textContent = String(n);
        badge.hidden = false;
        trigger.classList.add("is-active-filter");
        trigger.setAttribute("data-active-count", String(n));
        trigger.dataset.activeCount = String(n);
        const ariaText = `${label} (${n} active)`;
        trigger.setAttribute("aria-label", ariaText);
        trigger.title = detail ? `${ariaText}: ${detail}` : ariaText;
      } else {
        badgeSep.textContent = "";
        badgeSep.hidden = true;
        badge.textContent = "";
        badge.hidden = true;
        trigger.classList.remove("is-active-filter");
        trigger.removeAttribute("data-active-count");
        delete trigger.dataset.activeCount;
        trigger.setAttribute("aria-label", label);
        trigger.title = label;
      }
    }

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
    function focusableItems() {
      const items = [...popup.querySelectorAll(focusable)].filter(available);
      if (items.length > 1 && typeof items[0].compareDocumentPosition === "function") {
        items.sort((a, b) => (a === b ? 0 : (a.compareDocumentPosition(b) & 4 ? -1 : 1)));
      }
      return items;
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
      const auto = popup.querySelector("[autofocus]");
      const target = (auto && available(auto)) ? auto : focusableItems()[0];
      if (target) {
        target.focus({ preventScroll: true });
      } else {
        if (!popup.hasAttribute?.("tabindex")) popup.tabIndex = -1;
        popup.focus?.({ preventScroll: true });
      }
    }
    function close(restore = false) {
      if (opened()) popup.hidePopover();
      if (restore && available(trigger)) trigger.focus({ preventScroll: true });
    }
    const entry = { trigger, popup, opened, close, position, setBadge };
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
      if (event.key === "Escape" && opened() && !event.isComposing && event.keyCode !== 229 && !event.defaultPrevented) {
        event.preventDefault();
        event.stopPropagation();
        close(true);
        return;
      }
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
      if (event.key === "Tab" && !event.altKey && !event.ctrlKey && !event.metaKey) {
        const items = focusableItems();
        if (!items.length) {
          event.preventDefault();
          event.stopPropagation();
          close(true);
          return;
        }
        const first = items[0];
        const last = items[items.length - 1];
        const active = document.activeElement;
        if (event.shiftKey) {
          if (active === first || active === popup || !popup.contains(active)) {
            event.preventDefault();
            event.stopPropagation();
            last.focus({ preventScroll: true });
          }
        } else if (active === last || active === popup || !popup.contains(active)) {
          event.preventDefault();
          event.stopPropagation();
          first.focus({ preventScroll: true });
        }
        return;
      }
      if (!actionKeys || event.target?.matches?.("input, select, textarea")) return;
      if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
        const actions = focusableItems();
        if (!actions.length) return;
        event.preventDefault();
        const index = actions.indexOf(document.activeElement);
        const next = event.key === "Home" ? 0 : event.key === "End" ? actions.length - 1
          : (index + (event.key === "ArrowUp" ? -1 : 1) + actions.length) % actions.length;
        actions[next].focus({ preventScroll: true });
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
    for (const details of [recipient, scope, searchDates]) {
      if (details) details.open = false;
    }
    const toMeBtn = get("list-to-me");
    const filesBtn = get("list-has-files");
    const filtersActions = document.createElement("div");
    filtersActions.className = "compact-filter-options";
    filtersActions.append(toMeBtn, filesBtn);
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
    chip.classList.add("compact-condition-chip");
    const active = [
      ["recipient", () => get("recipient-filter-clear").click()],
      ["files", () => get("list-has-files").click()],
      ["to-me", () => get("list-to-me").click()],
    ].map(([key, clear]) => {
      const node = button("", "compact-clear-" + key);
      node.classList.add("compact-condition-chip");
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
    inbox = { filters, search, searchInput, submitted: () => submitted, resetSubmit: () => { submitted = false; },
      conditions, chip, active, quick, toMeBtn, filesBtn };
  }

  function paintInbox({ recipient, files, toMe }) {
    if (!inbox) return;
    const activeFiles = !!files;
    const activeToMe = !!toMe;
    if (inbox.toMeBtn) {
      inbox.toMeBtn.textContent = activeToMe ? "To Me ×" : "To Me";
      inbox.toMeBtn.setAttribute("aria-label", activeToMe ? "To Me, clear filter" : "To Me");
      inbox.toMeBtn.classList.toggle("is-active-chip", activeToMe);
    }
    if (inbox.filesBtn) {
      inbox.filesBtn.textContent = activeFiles ? "Has files ×" : "Has files";
      inbox.filesBtn.setAttribute("aria-label", activeFiles ? "Has files, clear filter" : "Has files");
      inbox.filesBtn.classList.toggle("is-active-chip", activeFiles);
    }
    const labels = [recipient, activeFiles ? "Has files" : "", activeToMe ? "To Me" : ""];
    for (const [index, chip] of inbox.active.entries()) {
      chip.hidden = !labels[index];
      chip.textContent = labels[index] ? labels[index] + " ×" : "";
      if (labels[index]) chip.setAttribute("aria-label", "Clear " + labels[index] + " filter");
    }
    const activeLabels = labels.filter(Boolean);
    inbox.filters.setBadge(activeLabels.length, activeLabels.join(", "));
    inbox.conditions.hidden = inbox.chip.hidden && !activeLabels.length;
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

  function actionLabel(node) {
    const label = (node?.getAttribute?.("aria-label") || node?.textContent || node?.dataset?.action || "").trim();
    if (!label) return "";
    return label.charAt(0).toUpperCase() + label.slice(1);
  }

  function cleanupReaderState() {
    if (readerLayoutFrame && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(readerLayoutFrame);
      readerLayoutFrame = 0;
    }
    readerObserver?.disconnect();
    readerObserver = null;
    readerViewObserver?.disconnect();
    readerViewObserver = null;
    for (const previous of readerPanels) {
      previous.close(false);
      managedPanels.delete(previous);
    }
    readerPanels = [];
    pruneManagedPanels();
  }

  function mountReader(pane) {
    if (!HTMLElement.prototype.showPopover) return;
    const bar = pane?.querySelector(":scope > .reader-actions");
    if (bar?.classList.contains("compact-reader")) return;
    cleanupReaderState();
    if (!bar) return;
    const find = action => bar.querySelector('[data-action="' + action + '"]');
    const historyNav = bar.querySelector(".reader-history-nav");
    const resumeDraft = find("resume-draft");
    const reply = find("reply"), replyAll = find("reply-all"), forward = find("forward");
    const archive = find("archive"), move = find("move"), trash = find("trash"), close = find("close-reader");
    const summary = bar.querySelector(".reader-summary-actions");
    const view = panel("compact-reader-view", "View", true);
    const more = panel("compact-reader-more", "More", true);
    readerPanels = [view, more];
    let summaryAction = null;
    let retryBody = null;
    if (summary) {
      for (const node of [...summary.children]) {
        if (node.dataset?.action === "summary") {
          summaryAction = node;
          node.remove();
        } else if (node.dataset?.action === "retry-body") {
          retryBody = node;
          node.remove();
        }
      }
      view.popup.append(summary);
    }
    for (const node of [find("timeline"), find("open-in-new-window"), find("reader-conversation-files")]) {
      if (node) view.popup.append(node);
    }

    const suggest = find("suggest");
    const starGroup = bar.querySelector(".reader-star-group");
    const star = find("star");
    const translate = bar.querySelector(".translate");
    const extraStarNodes = starGroup
      ? [...starGroup.children].filter(node => node !== star && node !== translate)
      : [];
    const spam = find("mark-spam") || find("not-spam");
    const snooze = find("snooze");
    const copyLocal = find("copy-local");
    const exportLocal = find("export-local");
    const dsnRedraft = find("dsn-redraft");
    const menus = bar.querySelector(".reader-menus");

    for (const node of [
      historyNav, resumeDraft, reply, replyAll, forward, archive, move, trash, close,
      suggest, starGroup, star, translate, spam, snooze, copyLocal, exportLocal, dsnRedraft, menus,
      ...extraStarNodes,
    ]) {
      node?.remove();
    }
    const remainingActions = [...bar.children];
    for (const node of remainingActions) node.remove();

    function buildMoreSection(key, title, nodes) {
      const items = nodes.filter(Boolean);
      if (!items.length) return null;
      const section = document.createElement("div");
      section.className = "compact-menu-section";
      section.dataset.section = key;
      section.setAttribute("role", "group");
      const heading = document.createElement("div");
      heading.className = "compact-menu-heading";
      heading.id = `compact-reader-more-sec-${key}`;
      heading.textContent = title;
      section.setAttribute("aria-labelledby", heading.id);
      const list = document.createElement("div");
      list.className = "compact-menu-items";
      list.append(...items);
      section.append(heading, list);
      return section;
    }

    const overflow = document.createElement("div");
    overflow.className = "compact-reader-secondary compact-menu-overflow";
    overflow.hidden = true;
    more.popup.append(overflow);

    const aiSection = buildMoreSection("ai", "AI", [summaryAction, translate, suggest]);
    const organizeSection = buildMoreSection("organize", "Organize", [
      star,
      snooze,
      spam,
      move,
      copyLocal,
      ...extraStarNodes,
      menus && menus.children.length > 0 ? menus : null,
    ]);
    const advancedSection = buildMoreSection("advanced", "Advanced", [
      exportLocal,
      retryBody,
      dsnRedraft,
      ...remainingActions,
    ]);
    for (const section of [aiSection, organizeSection, advancedSection]) {
      if (section) more.popup.append(section);
    }

    const space = document.createElement("span");
    space.className = "compact-reader-space";
    const secondary = document.createElement("div");
    secondary.className = "compact-reader-secondary";
    const coreSecondary = [forward, archive, trash].filter(Boolean);
    for (const node of coreSecondary) secondary.append(node);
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

    let viewObs = null;
    let lastViewBadgeCount = -1;
    let layoutInitialized = false;
    function activeViewLabels() {
      const names = [];
      for (const node of view.popup.querySelectorAll("button, input")) {
        if (!node || node.hidden || node.closest?.("[hidden]")) continue;
        if (node.tagName === "INPUT") {
          if (node.type === "checkbox" && node.checked) {
            names.push((node.getAttribute("aria-label") || node.name || "Option").trim());
          }
          continue;
        }
        const pressed = node.getAttribute("aria-pressed") === "true";
        const widthActive = node.classList?.contains("reader-width") && node.textContent.trim() === "Original width";
        const filesExpanded = node.dataset?.action === "reader-conversation-files" && node.getAttribute("aria-expanded") === "true";
        if (pressed || widthActive || filesExpanded) {
          const text = widthActive
            ? "Comfortable width"
            : (node.getAttribute("aria-label") || node.textContent || "").trim();
          if (text) names.push(text);
        }
      }
      return names;
    }
    function syncViewBadge() {
      if (!bar.isConnected) {
        viewObs?.disconnect();
        if (readerViewObserver === viewObs) readerViewObserver = null;
        return;
      }
      const activeNames = activeViewLabels();
      const nextCount = activeNames.length;
      const countChanged = nextCount !== lastViewBadgeCount;
      lastViewBadgeCount = nextCount;
      view.setBadge(nextCount, activeNames.join(", "));
      if (layoutInitialized && countChanged && bar.isConnected) layout(true);
    }
    view.popup.addEventListener("click", syncViewBadge);
    view.popup.addEventListener("change", syncViewBadge);
    if (typeof MutationObserver === "function") {
      viewObs = new MutationObserver(syncViewBadge);
      readerViewObserver = viewObs;
      viewObs.observe(view.popup, {
        subtree: true,
        childList: true,
        attributes: true,
        attributeFilter: ["aria-pressed", "aria-expanded", "hidden"],
        characterData: true,
      });
    }
    syncViewBadge();

    function syncMoreSummary() {
      const moved = [forward, archive, trash]
        .filter(action => action && action.parentNode === overflow && !action.hidden)
        .map(actionLabel)
        .filter(Boolean);
      overflow.hidden = moved.length === 0;
      if (moved.length > 0) {
        const text = `More (${moved.length} moved: ${moved.join(", ")})`;
        more.trigger.setAttribute("data-overflow-count", String(moved.length));
        more.trigger.dataset.overflowCount = String(moved.length);
        more.trigger.setAttribute("aria-label", text);
        more.trigger.title = text;
      } else {
        more.trigger.removeAttribute("data-overflow-count");
        delete more.trigger.dataset.overflowCount;
        more.trigger.setAttribute("aria-label", "More");
        more.trigger.title = "More";
      }
    }

    const ICON_ONLY_MAX_WIDTH = 620;
    let lastLayoutWidth = -1;
    function layout(force = false) {
      if (!bar.isConnected) {
        if (readerLayoutFrame && typeof cancelAnimationFrame === "function") {
          cancelAnimationFrame(readerLayoutFrame);
          readerLayoutFrame = 0;
        }
        observer.disconnect();
        if (readerObserver === observer) readerObserver = null;
        viewObs?.disconnect();
        if (readerViewObserver === viewObs) readerViewObserver = null;
        for (const panelEntry of [view, more]) {
          panelEntry.close(false);
          managedPanels.delete(panelEntry);
        }
        readerPanels = readerPanels.filter(entry => entry !== view && entry !== more);
        return;
      }
      const width = bar.clientWidth;
      if (!force && width === lastLayoutWidth) return;
      lastLayoutWidth = width;
      bar.classList.remove("compact-reader-wrap");
      const place = (action, target) => {
        if (!action || action.parentNode === target) return;
        if (document.activeElement === action && target === overflow && !more.opened()) more.trigger.focus({ preventScroll: true });
        if (target === secondary) {
          const idx = coreSecondary.indexOf(action);
          const nextSibling = coreSecondary.slice(idx + 1).find(node => node.parentNode === secondary) || null;
          secondary.insertBefore(action, nextSibling);
          return;
        }
        target.append(action);
      };
      for (const action of coreSecondary) place(action, secondary);
      let iconOnly = width > 0 && width <= ICON_ONLY_MAX_WIDTH;
      bar.classList.toggle("compact-reader-icon-only", iconOnly);
      if (!iconOnly && width > 0 && bar.scrollWidth > width) {
        iconOnly = true;
        bar.classList.add("compact-reader-icon-only");
      }
      if (width > 0 && width < 250) {
        place(forward, overflow);
        if (width < 220) place(archive, overflow);
      }
      for (const action of [forward, archive, trash]) {
        if (width <= 0 || bar.scrollWidth <= width) break;
        if (action?.parentNode === secondary) place(action, overflow);
      }
      bar.classList.toggle("compact-reader-wrap", width > 0 && bar.scrollWidth > width);
      syncMoreSummary();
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
    layoutInitialized = true;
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
