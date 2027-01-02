(function () {
  "use strict";

  const BLOCK_DISPLAY = /^(block|list-item|table(?:-row|-cell|-row-group|-header-group|-footer-group)?|flow-root|flex|grid)$/;
  const CLIPPED = /^(hidden|clip)$/;
  const SKIP = new Set(["SCRIPT", "STYLE", "TEMPLATE", "NOSCRIPT"]);
  const PLAIN_INLINE = new Set([
    "A", "ABBR", "B", "BDI", "BDO", "CITE", "CODE", "DATA", "DEL", "DFN",
    "EM", "FONT", "I", "INS", "KBD", "MARK", "Q", "S", "SAMP", "SMALL",
    "SPAN", "STRONG", "SUB", "SUP", "TIME", "U", "VAR", "WBR",
  ]);
  const NON_ASCII = /[^\x00-\x7F]/;
  const ALL_MARKS = "reader-find";
  const ACTIVE_MARK = "reader-find-current";
  const PAINTED_MATCHES = 500;
  const SVG_NS = "http://www.w3.org/2000/svg";

  function makeIcon(doc, familyClass, shapes, size = 14) {
    if (!doc || typeof doc.createElementNS !== "function") return null;
    const svg = doc.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", `ico ${familyClass}`);
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", String(size));
    svg.setAttribute("height", String(size));
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    for (const shape of shapes) {
      const node = doc.createElementNS(SVG_NS, shape.tag);
      if (shape.part) node.setAttribute("class", `ico-p ${shape.part}`);
      for (const [k, v] of Object.entries(shape.attrs || {})) {
        node.setAttribute(k, String(v));
      }
      if (Array.isArray(shape.children)) {
        for (const child of shape.children) {
          const childNode = doc.createElementNS(SVG_NS, child.tag);
          if (child.part) childNode.setAttribute("class", `ico-p ${child.part}`);
          for (const [ck, cv] of Object.entries(child.attrs || {})) {
            childNode.setAttribute(ck, String(cv));
          }
          node.appendChild(childNode);
        }
      }
      svg.appendChild(node);
    }
    return svg;
  }

  function setButtonIconLabel(doc, btn, svg, label) {
    if (svg && doc && typeof doc.createTextNode === "function") {
      btn.replaceChildren(svg, doc.createTextNode(label));
    } else {
      btn.textContent = label;
    }
  }

  function toAsciiLower(text) {
    if (!NON_ASCII.test(text)) return text.toLowerCase();
    // Preserve exact UTF-16 code unit indices while matching Unicode /iu ASCII folds.
    return text.replace(/[A-Z\u212a\u017f]/g, ch => (
      ch === "\u212a" ? "k" : ch === "\u017f" ? "s" : ch.toLowerCase()
    ));
  }

  function textIndex(root) {
    const doc = root.ownerDocument;
    const win = doc.defaultView;
    const hasCustomStyle = Boolean(root.querySelector?.("style"));
    const parts = [];
    let length = 0;
    let pendingSpace;
    function space(position) {
      if (length) pendingSpace ||= position;
    }

    function addText(node) {
      const data = node.data;
      if (!data) return;
      if (!/\s/.test(data)) {
        if (pendingSpace) {
          parts.push({ text: " ", start: length++, ...pendingSpace, separator: true });
          pendingSpace = null;
        }
        parts.push({ text: data, start: length, node, offset: 0 });
        length += data.length;
        return;
      }
      for (const match of data.matchAll(/\s+|\S+/gu)) {
        const offset = match.index;
        const text = match[0];
        if (/^\s/u.test(text)) {
          space({ node, offset });
        } else {
          if (pendingSpace) {
            parts.push({ text: " ", start: length++, ...pendingSpace, separator: true });
            pendingSpace = null;
          }
          parts.push({ text, start: length, node, offset });
          length += text.length;
        }
      }
    }

    function walk(node, visibility = "visible", insideFoldedQuote = false) {
      if (node.nodeType === 3) {
        if (visibility === "visible") addText(node);
        return;
      }
      if (node.nodeType !== 1 || SKIP.has(node.tagName)) return;
      if (node.hasAttribute("data-quote-toggle")) return;
      const isFoldedPanel = node.hasAttribute("data-quote-panel") && node.hidden;
      if (node.hidden && !isFoldedPanel) return;
      if (isFoldedPanel) {
        space({ node, offset: 0 });
        for (const child of node.childNodes) walk(child, "visible", true);
        space({ node, offset: 0 });
        return;
      }
      if (!hasCustomStyle && PLAIN_INLINE.has(node.tagName)
          && !node.hasAttribute("class") && !node.hasAttribute("style")
          && !(node.style && node.style.length) && !node.hasAttribute("hidden")) {
        for (const child of node.childNodes) walk(child, visibility, insideFoldedQuote);
        return;
      }
      const style = win.getComputedStyle(node);
      if (style.display === "none" || style.contentVisibility === "hidden" || style.opacity === "0") return;
      // HTML mail often hides preheader text in a zero-height clipping box.
      // Inline boxes report 0 for clientWidth/clientHeight even when visible.
      if (!insideFoldedQuote && style.display !== "" && style.display !== "inline"
          && ((CLIPPED.test(style.overflowY) && node.clientHeight === 0)
              || (CLIPPED.test(style.overflowX) && node.clientWidth === 0))) return;
      const boundary = node.tagName === "BR" || BLOCK_DISPLAY.test(style.display);
      if (boundary) space({ node, offset: 0 });
      if (node.tagName === "DETAILS" && !node.open) {
        const summary = Array.from(node.children).find(child => child.tagName === "SUMMARY");
        if (summary) walk(summary, style.visibility, insideFoldedQuote);
      } else {
        for (const child of node.childNodes) walk(child, style.visibility, insideFoldedQuote);
      }
      if (boundary) space({ node, offset: 0 });
    }
    walk(root);
    const text = parts.map(part => part.text).join("");
    return { doc, parts, text, asciiLower: toAsciiLower(text) };
  }

  function rangeAt(index, start, length) {
    if (start < 0 || length <= 0) return null;
    function partAt(position) {
      let lo = 0;
      let hi = index.parts.length;
      while (lo < hi) {
        const mid = (lo + hi) >>> 1;
        const part = index.parts[mid];
        if (position < part.start + part.text.length) hi = mid;
        else lo = mid + 1;
      }
      return index.parts[lo];
    }
    const stop = start + length - 1;
    const first = partAt(start);
    const last = partAt(stop);
    if (!first || !last || first.separator || last.separator) return null;
    const range = index.doc.createRange();
    range.setStart(first.node, first.offset + start - first.start);
    range.setEnd(last.node, last.offset + stop - last.start + 1);
    return range;
  }

  function isRelevantMutation(record) {
    const target = record.target;
    if (record.type === "attributes") {
      if (!target || target.nodeType !== 1) return true;
      if (SKIP.has(target.tagName)) return false;
      if (target.tagName === "IMG" && record.attributeName === "style") return false;
      if (target.hasAttribute("data-quote-panel") && record.attributeName === "hidden") return false;
      if (target.hasAttribute("data-quote-toggle")) return false;
      return true;
    }
    if (target?.nodeType === 1 && target.hasAttribute("data-quote-toggle")) return false;
    if (target?.parentElement?.hasAttribute?.("data-quote-toggle")) return false;
    return true;
  }

  function matchPage(index, input, from, countAll) {
    const needle = input.replace(/\s+/gu, " ").trim();
    if (!needle) return { total: 0, offsets: [] };
    const offsets = [];
    let total = 0;
    if (!NON_ASCII.test(needle)) {
      const lowerNeedle = needle.toLowerCase();
      const needleLen = lowerNeedle.length;
      const haystack = index.asciiLower;
      let pos = 0;
      while ((pos = haystack.indexOf(lowerNeedle, pos)) !== -1) {
        if (total >= from && offsets.length < PAINTED_MATCHES) {
          offsets.push({ start: pos, length: needleLen });
        }
        total++;
        if (!countAll && offsets.length === PAINTED_MATCHES) break;
        pos += needleLen;
      }
      return { total, offsets };
    }
    const literal = needle.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    for (const match of index.text.matchAll(new RegExp(literal, "giu"))) {
      if (total >= from && offsets.length < PAINTED_MATCHES) {
        offsets.push({ start: match.index, length: match[0].length });
      }
      total++;
      if (!countAll && offsets.length === PAINTED_MATCHES) break;
    }
    return { total, offsets };
  }

  function stickyChromeHeight(scroll) {
    let total = 0;
    for (const selector of [":scope > .reader-actions", "form.reader-find"]) {
      const node = scroll.querySelector?.(selector);
      if (!node || node.hidden) continue;
      const height = node.getBoundingClientRect?.().height || node.offsetHeight || 0;
      if (Number.isFinite(height) && height > 0) total += height;
    }
    return total;
  }

  function expandFoldedQuotes(range) {
    const win = range?.startContainer?.ownerDocument?.defaultView;
    let expanded = false;
    for (const container of [range?.startContainer, range?.endContainer]) {
      if (!container) continue;
      if (typeof win?.morrowReaderQuoteFold?.reveal === "function") {
        if (win.morrowReaderQuoteFold.reveal(container)) expanded = true;
        continue;
      }
      let cur = container.nodeType === 1 ? container : container.parentElement;
      while (cur) {
        if (cur.classList?.contains("reader-quote-history") && cur.dataset.quoteFolded === "true") {
          const panel = cur.querySelector(":scope > [data-quote-panel]") || cur.querySelector("[data-quote-panel]");
          const toggle = cur.querySelector(":scope > [data-quote-toggle]") || cur.querySelector("[data-quote-toggle]");
          cur.dataset.quoteFolded = "false";
          if (panel) panel.hidden = false;
          if (toggle) {
            toggle.setAttribute("aria-expanded", "true");
            toggle.textContent = "Hide quoted history";
          }
          expanded = true;
        }
        cur = cur.parentElement;
      }
    }
    return expanded;
  }

  function reveal(root, range) {
    const target = range.startContainer.parentElement;
    target?.scrollIntoView({ block: "nearest", inline: "nearest", behavior: "instant" });
    const scroll = root.closest("#reader, .reader");
    if (!scroll) return;
    const box = range.getClientRects()[0] || range.getBoundingClientRect();
    const bounds = scroll.getBoundingClientRect();
    const visibleTop = Math.min(bounds.bottom, bounds.top + stickyChromeHeight(scroll));
    const visibleCenter = visibleTop + Math.max(0, bounds.bottom - visibleTop) / 2;
    scroll.scrollTop += box.top + box.height / 2 - visibleCenter;
  }

  function createReaderFind(doc) {
    const win = doc.defaultView;
    const highlights = win.CSS.highlights;
    const panel = doc.createElement("form");
    panel.className = "reader-find";
    panel.hidden = true;
    panel.setAttribute("role", "search");
    panel.setAttribute("aria-label", "Find in this email");

    const input = doc.createElement("input");
    input.type = "search";
    input.maxLength = 256;
    input.spellcheck = false;
    input.autocomplete = "off";
    input.placeholder = "Find in this email";
    input.setAttribute("aria-label", input.placeholder);
    const status = doc.createElement("span");
    status.setAttribute("role", "status");

    function button(label, iconSpec, act) {
      const item = doc.createElement("button");
      item.type = "button";
      item.className = "ghost";
      const svg = iconSpec ? makeIcon(doc, iconSpec.family, iconSpec.shapes, 13) : null;
      setButtonIconLabel(doc, item, svg, label);
      item.addEventListener("click", act);
      return item;
    }
    const previous = button(
      "Previous",
      { family: "ico-chev-l", shapes: [{ tag: "polyline", part: "ico-head", attrs: { points: "15 18 9 12 15 6" } }] },
      () => { flushSearch(); step(-1); },
    );
    const next = button(
      "Next",
      { family: "ico-chev-r", shapes: [{ tag: "polyline", part: "ico-head", attrs: { points: "9 18 15 12 9 6" } }] },
      () => { flushSearch(); step(1); },
    );
    const done = button(
      "Close",
      {
        family: "ico-close",
        shapes: [{
          tag: "g",
          part: "ico-cross",
          children: [
            { tag: "line", attrs: { x1: 18, y1: 6, x2: 6, y2: 18 } },
            { tag: "line", attrs: { x1: 6, y1: 6, x2: 18, y2: 18 } },
          ],
        }],
      },
      () => close(true),
    );
    panel.append(input, previous, next, done, status);

    let root, savedFocus, index, total = 0, offsets = [], selected = 0, paintedFrom = -1;
    let pendingFrame = 0, pendingSearch = false, pendingShow = false, pendingInvalidate = false;
    let panelObserver = null;
    const scheduleFrame = typeof win.requestAnimationFrame === "function"
      ? fn => win.requestAnimationFrame(fn)
      : fn => win.setTimeout(fn, 0);
    const cancelFrame = typeof win.cancelAnimationFrame === "function"
      ? id => win.cancelAnimationFrame(id)
      : id => win.clearTimeout(id);
    function cancelSearch() {
      if (pendingFrame) {
        cancelFrame(pendingFrame);
        pendingFrame = 0;
      }
      pendingSearch = pendingShow = pendingInvalidate = false;
    }
    function flushSearch() {
      if (!pendingSearch) return;
      const show = pendingShow;
      const invalidate = pendingInvalidate;
      cancelSearch();
      search(show, invalidate);
    }
    function scheduleSearch(show, invalidate) {
      pendingSearch = true;
      if (show) pendingShow = true;
      if (invalidate) pendingInvalidate = true;
      if (pendingFrame) return;
      pendingFrame = scheduleFrame(() => {
        pendingFrame = 0;
        flushSearch();
      });
    }
    const observer = new win.MutationObserver(records => {
      if (records.some(isRelevantMutation)) scheduleSearch(false, true);
    });
    function paint(show) {
      highlights.delete(ACTIVE_MARK);
      previous.disabled = next.disabled = total === 0;
      status.textContent = total ? `${selected + 1} of ${total}` : input.value.trim() ? "No matches" : "";
      if (!total) return;
      if (paintedFrom < 0 || selected < paintedFrom || selected >= paintedFrom + PAINTED_MATCHES) {
        paintedFrom = Math.floor(selected / PAINTED_MATCHES) * PAINTED_MATCHES;
        const group = new win.Highlight();
        const previousPage = index.page;
        if (paintedFrom !== previousPage) offsets = matchPage(index, input.value, paintedFrom, false).offsets;
        index.page = paintedFrom;
        for (const match of offsets) {
          const r = rangeAt(index, match.start, match.length);
          if (r) group.add(r);
        }
        highlights.set(ALL_MARKS, group);
      }
      const match = offsets[selected - paintedFrom];
      const range = match ? rangeAt(index, match.start, match.length) : null;
      if (!range) return;
      if (show && expandFoldedQuotes(range)) observer.takeRecords();
      highlights.set(ACTIVE_MARK, new win.Highlight(range));
      if (show) reveal(root, range);
    }
    function step(delta) {
      if (!total) return;
      selected = (selected + delta + total) % total;
      paint(true);
    }
    function search(show = true, invalidate = !show) {
      cancelSearch();
      if (!root?.isConnected) return close();
      if (invalidate) index = null;
      if (input.value.trim()) index ||= textIndex(root);
      else index = null;
      if (index) index.page = 0;
      ({ total, offsets } = index ? matchPage(index, input.value, 0, true) : { total: 0, offsets: [] });
      selected = show ? 0 : Math.min(selected, Math.max(0, total - 1));
      paintedFrom = -1;
      highlights.delete(ALL_MARKS);
      paint(show);
    }
    function syncStickyPane(node) {
      const pane = node?.closest?.("#reader");
      if (pane) win.morrowReaderSticky?.sync?.(pane);
    }
    function syncPanelHeight() {
      if (panel.hidden || !panel.isConnected) {
        panel.style.removeProperty("--reader-find-height");
        return;
      }
      const rectHeight = panel.getBoundingClientRect?.().height;
      const height = Number.isFinite(rectHeight) && rectHeight > 0
        ? rectHeight
        : (Number.isFinite(panel.offsetHeight) && panel.offsetHeight > 0 ? panel.offsetHeight : 0);
      if (height > 0) panel.style.setProperty("--reader-find-height", `${height}px`);
      else panel.style.removeProperty("--reader-find-height");
    }
    function close(restoreFocus = false) {
      const pane = panel.closest?.("#reader");
      cancelSearch();
      panelObserver?.disconnect();
      panelObserver = null;
      panel.hidden = true;
      panel.style.removeProperty("--reader-find-height");
      panel.remove();
      syncStickyPane(pane);
      input.value = "";
      total = 0;
      offsets = [];
      index = null;
      observer.takeRecords();
      observer.disconnect();
      root = null;
      highlights.delete(ALL_MARKS);
      paint(false);
      if (restoreFocus && savedFocus?.isConnected) {
        (win.morrowCompactMail?.focusTarget(savedFocus) || savedFocus).focus({ preventScroll: true });
      }
      savedFocus = null;
    }
    input.addEventListener("input", () => scheduleSearch(true, false));
    panel.addEventListener("submit", event => {
      event.preventDefault();
      flushSearch();
      step(1);
    });
    panel.addEventListener("keydown", event => {
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key === "Escape") {
        event.stopPropagation();
        event.preventDefault();
        close(true);
      } else if (event.target === input && event.key === "Enter") {
        event.preventDefault();
        flushSearch();
        step(event.shiftKey ? -1 : 1);
      }
    });
    return {
      open(body, focusTarget, anchor = body) {
        if (!body?.isConnected) return false;
        const mountTarget = anchor?.isConnected ? anchor : body;
        if (root !== body) {
          close();
          root = body;
          observer.observe(root, {
            subtree: true, childList: true, characterData: true, attributes: true,
            attributeFilter: ["hidden", "class", "style", "open"],
          });
          savedFocus = focusTarget;
        }
        const pane = mountTarget.closest?.("#reader, .reader");
        const stickyActions = pane?.querySelector?.(":scope > .reader-actions");
        if (stickyActions && stickyActions.parentNode === pane) {
          if (panel.parentNode !== pane || panel.previousElementSibling !== stickyActions) {
            stickyActions.after(panel);
          }
        } else if (pane && pane === mountTarget.parentNode) {
          if (panel.parentNode !== pane || panel !== pane.firstElementChild) {
            pane.prepend(panel);
          }
        } else if (!panel.isConnected || panel.parentNode !== mountTarget.parentNode) {
          mountTarget.before(panel);
        }
        panel.hidden = false;
        syncPanelHeight();
        if (!panelObserver && typeof win.ResizeObserver === "function") {
          panelObserver = new win.ResizeObserver(() => {
            syncPanelHeight();
            syncStickyPane(panel);
          });
          panelObserver.observe(panel);
        }
        syncStickyPane(panel);
        paint(false);
        input.focus({ preventScroll: true });
        input.select();
        return true;
      },
      close,
      isOpen: () => !!(panel.isConnected && !panel.hidden),
      containsTarget: target => !!(target && panel.contains(target)),
    };
  }

  let disposePrevious;
  function clear() {
    disposePrevious?.();
    disposePrevious = null;
  }

  function mount(pane, controls, body, current) {
    clear();
    const doc = pane.ownerDocument;
    const win = doc.defaultView;
    if (!win.CSS?.highlights || typeof win.Highlight !== "function") return;

    let search;
    const trigger = doc.createElement("button");
    trigger.type = "button";
    trigger.className = "ghost reader-find-trigger";
    const searchIcon = makeIcon(doc, "ico-search", [
      { tag: "circle", part: "ico-lens", attrs: { cx: 11, cy: 11, r: 7 } },
      { tag: "line", part: "ico-lens", attrs: { x1: 21, y1: 21, x2: 16.65, y2: 16.65 } },
    ], 14);
    setButtonIconLabel(doc, trigger, searchIcon, "Find in this email");
    trigger.setAttribute("aria-keyshortcuts", "Control+F Meta+F");
    const available = () => current() && body.isConnected && body.getClientRects().length > 0;
    function open(focusTarget) {
      if (!available()) return;
      search ||= createReaderFind(doc);
      const anchor = body.parentElement !== pane && body.parentElement?.parentElement === pane
        ? body.parentElement : body;
      search.open(body, focusTarget, anchor);
    }
    trigger.addEventListener("click", () => open(trigger));
    controls.appendChild(trigger);
    function hasPopoverOpen() {
      try { return !!doc.querySelector(".compact-menu:popover-open"); } catch { return false; }
    }
    function shortcut(event) {
      if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return;
      if (event.key === "Escape" && !event.altKey && !event.metaKey && !event.ctrlKey && !event.shiftKey && search?.isOpen?.()) {
        const organizeMenu = doc.getElementById("organize-menu");
        const viewMenu = doc.getElementById("mail-view-menu");
        const columnMenu = doc.getElementById("mail-column-menu");
        const undoPopover = doc.getElementById("undo-details-popover");
        if (doc.querySelector("dialog[open]")
            || (organizeMenu && organizeMenu.hidden === false)
            || (viewMenu && viewMenu.hidden === false)
            || (columnMenu && columnMenu.hidden === false)
            || (undoPopover && !undoPopover.hidden)
            || hasPopoverOpen()
            || event.target?.closest?.("[role='dialog']")) return;
        event.preventDefault();
        event.stopPropagation();
        search.close(search.containsTarget(event.target));
        return;
      }
      if (event.key.toLowerCase() !== "f" ||
          !(event.metaKey || event.ctrlKey) || event.altKey || event.shiftKey ||
          doc.querySelector("dialog[open]") || !available()) return;
      if (!pane.contains(event.target) && event.target.closest?.("input, textarea, select, [contenteditable=true]")) return;
      event.preventDefault();
      event.stopPropagation();
      const active = doc.activeElement;
      const compact = active?.closest(".compact-menu");
      if (compact?.matches(":popover-open")) compact.hidePopover();
      open(compact?.compactOpener || (active === doc.body ? trigger : active));
    }
    doc.addEventListener("keydown", shortcut, true);
    disposePrevious = () => {
      doc.removeEventListener("keydown", shortcut, true);
      search?.close();
      trigger.remove();
    };
  }

  window.morrowReaderFind = { mount, clear };
})();
