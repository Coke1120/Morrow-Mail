"use strict";

(() => {
  const block = "p, li, pre, div";
  const maxBlocks = 1500;
  const maxText = 1024;

  function visible(element, reader, bounds = element.getBoundingClientRect()) {
    const win = reader.ownerDocument.defaultView;
    let { left, right, top, bottom } = bounds;
    if (left >= right || top >= bottom) return false;
    // Ignore the Reader's viewport here: a unique match can be brought into
    // view by scrolling it. A clip inside the message moves with its content.
    for (let node = element; node && node !== reader; node = node.parentElement) {
      if (node.hidden || node.matches("details:not([open]), .reader-quote-label")) return false;
      const style = win.getComputedStyle(node);
      if (style.display === "none" || style.visibility !== "visible"
          || style.opacity === "0" || style.contentVisibility === "hidden") return false;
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
      if (left >= right || top >= bottom) return false;
    }
    return true;
  }

  function paragraphs(reader) {
    const body = reader.querySelector('.body[aria-label="Message body"]');
    if (!body) return null;
    const candidates = body.querySelectorAll(block);
    if (candidates.length > maxBlocks) return null;
    return candidates;
  }

  function textOf(element, reader, bounds) {
    if (element.querySelector(block) || !visible(element, reader, bounds)) return "";
    // Treat paragraphs with hidden descendants as unsafe rather than keeping
    // invisible text in an anchor (innerText includes zero-opacity text).
    for (const child of element.querySelectorAll("[style], [hidden], details, .reader-quote-label")) {
      if (!visible(child, reader)) return "";
    }
    const text = element.innerText;
    if (!text || text.length > maxText) return "";
    return text.replace(/\s+/gu, " ").trim();
  }

  function unique(candidates, reader, text) {
    let match;
    for (const element of candidates) {
      if (textOf(element, reader) !== text) continue;
      if (match) return null;
      match = element;
    }
    return match;
  }

  function topOf(reader) {
    return reader.getBoundingClientRect().top + reader.clientTop;
  }

  function capture(reader) {
    if (reader.scrollTop <= 1) return null;
    const candidates = paragraphs(reader);
    if (!candidates) return {};
    const readerBox = reader.getBoundingClientRect();
    const top = readerBox.top + reader.clientTop, bottom = top + reader.clientHeight;
    const left = readerBox.left + reader.clientLeft, right = left + reader.clientWidth;
    for (const element of candidates) {
      const box = element.getBoundingClientRect();
      const bounds = { top: Math.max(top, box.top), bottom: Math.min(bottom, box.bottom),
        left: Math.max(left, box.left), right: Math.min(right, box.right) };
      if (bounds.left >= bounds.right || bounds.top >= bounds.bottom) continue;
      const text = textOf(element, reader, bounds);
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
    reader.prepend(status);
    reader.scrollTop = 0;
  }

  window.morrowReaderPosition = { capture, restore };
})();
