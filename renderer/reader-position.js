"use strict";

(() => {
  const block = "p, li, pre, div";
  const maxBlocks = 1500;
  const maxText = 1024;

  function clipTextRect(element, reader, bounds) {
    const win = reader.ownerDocument.defaultView;
    let { left, right, top, bottom } = bounds;
    if (left >= right || top >= bottom) return null;
    // Ignore the Reader's viewport here: a unique match can be brought into
    // view by scrolling it. A clip inside the message moves with its content.
    for (let node = element; node && node !== reader; node = node.parentElement) {
      if (node.hidden || node.matches("details:not([open])")) return null;
      const style = win.getComputedStyle(node);
      if (style.display === "none" || style.visibility !== "visible"
          || style.opacity === "0" || style.contentVisibility === "hidden") return null;
      const clipX = style.overflowX !== "visible";
      const clipY = style.overflowY !== "visible";
      if (!clipX && !clipY) continue;
      const box = node.getBoundingClientRect();
      if (clipX) {
        const edge = box.left + node.clientLeft;
        left = Math.max(left, edge);
        right = Math.min(right, edge + node.clientWidth);
      }
      if (clipY) {
        const edge = box.top + node.clientTop;
        top = Math.max(top, edge);
        bottom = Math.min(bottom, edge + node.clientHeight);
      }
      if (left >= right || top >= bottom) return null;
    }
    return { left, right, top, bottom };
  }

  function paragraphs(reader) {
    const body = reader.querySelector('.body[aria-label="Message body"]');
    if (!body) return null;
    const candidates = body.querySelectorAll(block);
    if (candidates.length > maxBlocks) return null;
    return candidates;
  }

  function overlaps(left, right) {
    return left.left < right.right && left.right > right.left && left.top < right.bottom && left.bottom > right.top;
  }

  function textOf(element, reader, viewport, expected) {
    if (element.querySelector(block)) return "";
    const rendered = element.innerText;
    if (!rendered || rendered.length > maxText) return "";
    const text = rendered.replace(/\s+/gu, " ").trim();
    if (!text || (expected && text !== expected)) return "";

    // The paragraph box can remain visible even when all its text overflows
    // a clip. Confirm rendered text fragments before using the paragraph.
    const doc = reader.ownerDocument;
    const walker = doc.createTreeWalker(element, doc.defaultView.NodeFilter.SHOW_TEXT);
    const range = doc.createRange();
    let textInView = false;
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      if (!/\S/u.test(node.data)) continue;
      range.selectNodeContents(node);
      const rects = Array.from(range.getClientRects()).filter(rect => rect.width > 0 && rect.height > 0);
      if (!rects.length) return "";
      for (const rect of rects) {
        const clipped = clipTextRect(node.parentElement, reader, rect);
        // A hidden fragment makes the full paragraph an unsafe identifier.
        if (!clipped) return "";
        if (!viewport || overlaps(clipped, viewport)) textInView = true;
      }
    }
    return textInView ? text : "";
  }

  function unique(candidates, reader, text) {
    let match;
    for (const element of candidates) {
      if (!textOf(element, reader, null, text)) continue;
      if (match) return null;
      match = element;
    }
    return match;
  }

  function stickyTopHeight(reader) {
    const bar = reader.querySelector?.(":scope > .reader-actions");
    if (!bar || bar.hidden) return 0;
    const height = bar.getBoundingClientRect?.().height || bar.offsetHeight || 0;
    return Number.isFinite(height) && height > 0 ? height : 0;
  }

  function topOf(reader) {
    return reader.getBoundingClientRect().top + reader.clientTop + stickyTopHeight(reader);
  }

  function capture(reader) {
    if (reader.scrollTop <= 1) return null;
    const candidates = paragraphs(reader);
    if (!candidates) return {};
    const readerBox = reader.getBoundingClientRect();
    const bottom = readerBox.top + reader.clientTop + reader.clientHeight;
    const top = Math.min(bottom, topOf(reader));
    const left = readerBox.left + reader.clientLeft, right = left + reader.clientWidth;
    const viewport = { top, bottom, left, right };
    for (const element of candidates) {
      const box = element.getBoundingClientRect();
      if (!overlaps(box, viewport)) continue;
      const text = textOf(element, reader, viewport);
      if (!text) continue;
      return unique(candidates, reader, text) ? { text, offset: box.top - top } : {};
    }
    return {};
  }

  function restore(reader, anchor) {
    if (!anchor) return;
    const candidates = anchor.text && paragraphs(reader);
    const match = candidates && unique(candidates, reader, anchor.text);
    if (match) {
      reader.scrollTop += match.getBoundingClientRect().top - topOf(reader) - anchor.offset;
      return;
    }
    const status = reader.ownerDocument.createElement("p");
    status.className = "hint reader-position-status";
    status.setAttribute("role", "status");
    status.textContent = "The previous reading position could not be found. Showing the start of the message.";
    const bar = reader.querySelector?.(":scope > .reader-actions");
    if (bar) bar.after(status);
    else reader.prepend(status);
    reader.scrollTop = 0;
  }

  window.morrowReaderPosition = { capture, restore };
})();
