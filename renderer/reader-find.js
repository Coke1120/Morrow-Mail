(function () {
  "use strict";

  const BLOCK_DISPLAY = /^(block|list-item|table(?:-row|-cell|-row-group|-header-group|-footer-group)?|flow-root|flex|grid)$/;
  const SKIP = new Set(["SCRIPT", "STYLE", "TEMPLATE", "NOSCRIPT"]);
  const ALL_MARKS = "reader-find";
  const ACTIVE_MARK = "reader-find-current";
  const SOURCE_MARK = "reader-question-source";
  const PAINTED_MATCHES = 500;

  function textIndex(root) {
    const win = root.ownerDocument.defaultView;
    const parts = [];
    let length = 0;
    let pendingSpace;
    function space(position) {
      if (length) pendingSpace ||= position;
    }

    const plain = root.classList.contains("is-plain");
    let plainQuote = null;
    function addText(node, line, start, quoted) {
      for (const match of line.matchAll(/\s+|\S+/gu)) {
        const offset = start + match.index;
        const text = match[0];
        if (/^\s/u.test(text)) {
          space({ node, offset });
        } else {
          if (pendingSpace) {
            parts.push({ text: " ", start: length++, ...pendingSpace, separator: true });
            pendingSpace = null;
          }
          parts.push({ text, start: length, node, offset, quoted });
          length += text.length;
        }
      }
    }

    function walk(node, quoted = false) {
      if (node.nodeType === 3) {
        if (plain) {
          for (const line of node.data.matchAll(/[^\n]+|\n/g)) {
            if (plainQuote === null && /\S/u.test(line[0])) plainQuote = /^\s*>/.test(line[0]);
            addText(node, line[0], line.index, plainQuote === true);
            if (line[0] === "\n") plainQuote = null;
          }
        } else {
          addText(node, node.data, 0, quoted);
        }
        return;
      }
      if (node.nodeType !== 1 || node.hidden || SKIP.has(node.tagName)) return;
      const style = win.getComputedStyle(node);
      if (style.display === "none" || /^(hidden|collapse)$/.test(style.visibility) ||
          style.contentVisibility === "hidden" || style.opacity === "0") return;
      const boundary = node.tagName === "BR" || BLOCK_DISPLAY.test(style.display);
      if (boundary) {
        space({ node, offset: 0 });
        if (plain) plainQuote = null;
      }
      const quote = quoted || node.matches("blockquote, .gmail_quote, .gmail_quote_container, .gmail_attr");
      if (node.tagName === "DETAILS" && !node.open) {
        const summary = Array.from(node.children).find(child => child.tagName === "SUMMARY");
        if (summary) walk(summary, quote);
      } else {
        for (const child of node.childNodes) walk(child, quote);
      }
      if (boundary) {
        space({ node, offset: 0 });
        if (plain) plainQuote = null;
      }
    }
    walk(root);
    return { doc: root.ownerDocument, parts, text: parts.map(part => part.text).join("") };
  }

  function rangeAt(index, start, length) {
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
    if (first.separator || last.separator) return null;
    const range = index.doc.createRange();
    range.setStart(first.node, first.offset + start - first.start);
    range.setEnd(last.node, last.offset + stop - last.start + 1);
    return range;
  }

  function matchPage(index, input, from, countAll) {
    const needle = input.replace(/\s+/gu, " ").trim();
    if (!needle) return { total: 0, offsets: [] };
    const literal = needle.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const offsets = [];
    let total = 0;
    for (const match of index.text.matchAll(new RegExp(literal, "giu"))) {
      if (total >= from && offsets.length < PAINTED_MATCHES) {
        offsets.push({ start: match.index, length: match[0].length });
      }
      total++;
      if (!countAll && offsets.length === PAINTED_MATCHES) break;
    }
    return { total, offsets };
  }

  function matchesReviewedText(root, sections) {
    const index = textIndex(root);
    if (index.text !== sections.map(section => section.text).join(" ")) return false;
    let partIndex = 0;
    let end = 0;
    for (const section of sections) {
      end += section.text.length;
      while (partIndex < index.parts.length && index.parts[partIndex].start < end) {
        const part = index.parts[partIndex++];
        if (!part.separator && (part.quoted !== section.quoted || part.start + part.text.length > end)) return false;
      }
      end++;
    }
    return true;
  }

  function locatePassage(root, text, quoted) {
    if (!root?.isConnected || typeof text !== "string" || !text || text.trim() !== text) return null;
    const index = textIndex(root);
    const start = index.text.indexOf(text);
    if (start < 0 || index.text.indexOf(text, start + 1) >= 0) return null;
    const end = start + text.length;
    if (typeof quoted === "boolean" && index.parts.some(part => !part.separator &&
        part.start < end && part.start + part.text.length > start && part.quoted !== quoted)) return null;
    return rangeAt(index, start, text.length);
  }

  function reveal(root, range) {
    const target = range.startContainer.parentElement;
    target?.scrollIntoView({ block: "center", inline: "nearest" });
    const scroll = root.closest("#reader, .reader");
    if (!scroll) return;
    const box = range.getClientRects()[0] || range.getBoundingClientRect();
    const bounds = scroll.getBoundingClientRect();
    scroll.scrollTop += box.top + box.height / 2 - bounds.top - bounds.height / 2;
  }

  function clearPassage(root) {
    root?.ownerDocument.defaultView.CSS.highlights.delete(SOURCE_MARK);
  }

  function highlightPassage(root, text, quoted) {
    const range = locatePassage(root, text, quoted);
    clearPassage(root);
    if (!range) return false;
    const win = root.ownerDocument.defaultView;
    win.CSS.highlights.set(SOURCE_MARK, new win.Highlight(range));
    reveal(root, range);
    return true;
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
    input.placeholder = "Find in this email";
    input.setAttribute("aria-label", input.placeholder);
    const status = doc.createElement("span");
    status.setAttribute("role", "status");

    function button(label, act) {
      const item = doc.createElement("button");
      item.type = "button";
      item.className = "ghost";
      item.textContent = label;
      item.addEventListener("click", act);
      return item;
    }
    const previous = button("Previous", () => step(-1));
    const next = button("Next", () => step(1));
    const done = button("Close", () => close(true));
    panel.append(input, previous, next, done, status);

    let root, savedFocus, index, total = 0, offsets = [], selected = 0, paintedFrom = -1;
    const observer = new win.MutationObserver(() => search(false));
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
        for (const match of offsets) group.add(rangeAt(index, match.start, match.length));
        highlights.set(ALL_MARKS, group);
      }
      const match = offsets[selected - paintedFrom];
      const range = rangeAt(index, match.start, match.length);
      highlights.set(ACTIVE_MARK, new win.Highlight(range));
      if (show) reveal(root, range);
    }
    function step(delta) {
      if (!total) return;
      selected = (selected + delta + total) % total;
      paint(true);
    }
    function search(show = true) {
      if (!root?.isConnected) return close();
      index = input.value.trim() ? textIndex(root) : null;
      if (index) index.page = 0;
      ({ total, offsets } = index ? matchPage(index, input.value, 0, true) : { total: 0, offsets: [] });
      selected = show ? 0 : Math.min(selected, Math.max(0, total - 1));
      paintedFrom = -1;
      highlights.delete(ALL_MARKS);
      paint(show);
    }
    function close(restoreFocus = false) {
      panel.hidden = true;
      panel.remove();
      input.value = "";
      total = 0;
      offsets = [];
      index = null;
      observer.disconnect();
      root = null;
      highlights.delete(ALL_MARKS);
      paint(false);
      if (restoreFocus && savedFocus?.isConnected) savedFocus.focus({ preventScroll: true });
      savedFocus = null;
    }
    input.addEventListener("input", () => search());
    panel.addEventListener("submit", event => {
      event.preventDefault();
      step(1);
    });
    panel.addEventListener("keydown", event => {
      if (event.key === "Escape") {
        event.stopPropagation();
        event.preventDefault();
        close(true);
      } else if (event.target === input && event.key === "Enter" && event.shiftKey) {
        event.preventDefault();
        step(-1);
      }
    });
    return {
      open(body) {
        if (!body?.isConnected) return false;
        if (root !== body) {
          close();
          root = body;
          observer.observe(root, {
            subtree: true, childList: true, characterData: true, attributes: true,
            attributeFilter: ["hidden", "class", "style", "open"],
          });
          savedFocus = doc.activeElement;
        }
        if (!panel.isConnected || panel.parentNode !== body.parentNode) body.before(panel);
        panel.hidden = false;
        input.focus();
        input.select();
        return true;
      },
      close,
    };
  }

  window.morrowReaderFind = { createReaderFind, highlightPassage, locatePassage, clearPassage, matchesReviewedText };
})();
