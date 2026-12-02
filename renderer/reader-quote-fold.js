(function () {
  "use strict";

  function disclosure(doc) {
    const fold = doc.createElement("details");
    fold.className = "reader-quote-fold";
    fold.open = true;
    const label = doc.createElement("summary");
    label.className = "reader-quote-label";
    // Keep the control label out of message selections and quoted replies.
    label.setAttribute("aria-label", "Quoted text");
    fold.append(label);
    return fold;
  }

  function foldHtml(root) {
    const quotes = Array.from(root.querySelectorAll("blockquote"))
      .filter(quote => quote.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }));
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
      const lines = paragraphs[index].split("\n");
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
