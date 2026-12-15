(function () {
  "use strict";

  function disclosure(doc) {
    const fold = doc.createElement("details");
    fold.className = "reader-quote-fold";
    const label = doc.createElement("summary");
    label.className = "reader-quote-label";
    // Keep the control label out of message selections and quoted replies.
    label.setAttribute("aria-label", "Quoted text");
    fold.append(label);
    return fold;
  }

  function isHiddenQuote(node, root) {
    const view = root.ownerDocument.defaultView;
    for (let cur = node; cur && cur !== root; cur = cur.parentElement) {
      if (cur.hidden || cur.style?.display === "none") return true;
      const style = view?.getComputedStyle?.(cur);
      if (!style) continue;
      if (style.display === "none" || style.visibility === "hidden" || style.visibility === "collapse"
        || style.contentVisibility === "hidden" || (style.opacity !== "" && Number(style.opacity) === 0)) {
        return true;
      }
    }
    return false;
  }

  function foldHtml(root) {
    const quotes = Array.from(root.querySelectorAll("blockquote"))
      .filter(quote => !isHiddenQuote(quote, root));
    for (const quote of quotes) {
      const fold = disclosure(root.ownerDocument);
      quote.before(fold);
      fold.append(quote);
    }
  }

  function foldPlain(root, text) {
    if (!text.includes(">")) return;
    const paragraphs = text.split(/\n\s*\n/).filter(part => part.trim());
    let inSignature = false;
    for (const [index, block] of Array.from(root.children).entries()) {
      const paragraph = paragraphs[index];
      if (!paragraph) continue;
      const rawLines = paragraph.split("\n");
      let startLine = 0;
      while (startLine < rawLines.length && !rawLines[startLine].trim()) startLine++;
      let endLine = rawLines.length - 1;
      while (endLine >= startLine && !rawLines[endLine].trim()) endLine--;
      const lines = rawLines.slice(startLine, endLine + 1);
      const kinds = lines.map(line => {
        if (/^-- \r?$/.test(line)) inSignature = true;
        return !inSignature && /^ {0,3}>(?:[> \t\r]|$)/.test(line);
      });
      if (!kinds.includes(true)) continue;
      // Keep the same trimming as the plain Reader and classify from the
      // original indentation, so a code line cannot become a quote.
      lines[0] = lines[0].trimStart();
      lines[lines.length - 1] = lines.at(-1).trimEnd();
      const pieces = root.ownerDocument.createDocumentFragment();
      let start = 0;
      for (let end = 1; end <= lines.length; end++) {
        if (end < lines.length && kinds[end] === kinds[start]) continue;
        const part = block.cloneNode(false);
        part.textContent = lines.slice(start, end).join("\n");
        if (kinds[start]) {
          const fold = disclosure(root.ownerDocument);
          fold.append(part);
          pieces.append(fold);
        } else {
          pieces.append(part);
        }
        start = end;
      }
      block.replaceWith(pieces);
    }
  }

  window.morrowReaderQuoteFold = {
    mount(root, plainText) {
      if (plainText === null) foldHtml(root);
      else foldPlain(root, plainText);
    },
  };
})();
