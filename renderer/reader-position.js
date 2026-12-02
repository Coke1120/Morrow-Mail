"use strict";

(() => {
  const block = "p, li, pre, div";
  const maxBlocks = 1500;
  const maxText = 1024;

  function visible(element, body) {
    const win = body.ownerDocument.defaultView;
    for (let node = element; node && node !== body.parentElement; node = node.parentElement) {
      if (node.hidden || node.matches("details:not([open]), .reader-quote-label")) return false;
      const style = win.getComputedStyle(node);
      if (style.display === "none" || style.visibility !== "visible"
          || style.opacity === "0" || style.contentVisibility === "hidden") return false;
      if ((/^(clip|hidden)$/.test(style.overflowY) && node.clientHeight === 0)
          || (/^(clip|hidden)$/.test(style.overflowX) && node.clientWidth === 0)) return false;
    }
    return true;
  }

  function paragraphs(reader) {
    const body = reader.querySelector('.body[aria-label="Message body"]');
    if (!body) return null;
    const candidates = body.querySelectorAll(block);
    if (candidates.length > maxBlocks) return null;
    return { body, candidates };
  }

  function textOf(element, body) {
    if (element.querySelector(block) || !visible(element, body)) return "";
    // Treat paragraphs with hidden descendants as unsafe rather than keeping
    // invisible text in an anchor (innerText includes zero-opacity text).
    for (const child of element.querySelectorAll("[style], [hidden], details, .reader-quote-label")) {
      if (!visible(child, body)) return "";
    }
    const text = element.innerText;
    if (!text || text.length > maxText) return "";
    return text.replace(/\s+/gu, " ").trim();
  }

  function unique(candidates, body, text) {
    let match;
    for (const element of candidates) {
      if (textOf(element, body) !== text) continue;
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
    const blocks = paragraphs(reader);
    if (!blocks) return {};
    const { body, candidates } = blocks;
    const readerBox = reader.getBoundingClientRect();
    const top = readerBox.top + reader.clientTop, bottom = top + reader.clientHeight;
    const left = readerBox.left + reader.clientLeft, right = left + reader.clientWidth;
    for (const element of candidates) {
      const box = element.getBoundingClientRect();
      if (box.bottom <= top || box.top >= bottom || box.right <= left || box.left >= right || !box.width || !box.height) continue;
      const text = textOf(element, body);
      if (!text) continue;
      return unique(candidates, body, text) ? { text, offset: box.top - top } : {};
    }
    return {};
  }

  function restore(reader, anchor) {
    if (!anchor) return;
    const blocks = anchor.text && paragraphs(reader);
    const match = blocks && unique(blocks.candidates, blocks.body, anchor.text);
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
