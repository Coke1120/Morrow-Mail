(function () {
  "use strict";

  const PALETTE_SIZE = 5;
  const MAX_PLAIN_QUOTE_DEPTH = 16;

  function applyQuoteStyle(quote, rawDepth) {
    const colorDepth = ((rawDepth - 1) % PALETTE_SIZE) + 1;
    quote.classList.add("reader-quote-block");
    quote.classList.toggle("reader-quote-deep", rawDepth > PALETTE_SIZE);
    quote.dataset.quoteDepth = String(colorDepth);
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

  function styleHtml(root) {
    const quotes = Array.from(root.querySelectorAll("blockquote"))
      .filter(quote => !isHiddenQuote(quote, root));
    for (const quote of quotes) {
      let ancestors = 0;
      for (let cur = quote.parentElement; cur && cur !== root; cur = cur.parentElement) {
        if (cur.classList.contains("reader-quote-block")) ancestors++;
      }
      applyQuoteStyle(quote, ancestors + 1);
    }
  }

  function classifyPlainLine(rawLine, inSignature) {
    if (/^-- \r?$/.test(rawLine)) {
      return { depth: 0, text: rawLine, inSignature: true };
    }
    if (inSignature || !/^ {0,3}>(?:[> \t\r]|$)/.test(rawLine)) {
      return { depth: 0, text: rawLine, inSignature };
    }
    const clean = rawLine.replace(/\r$/, "");
    let i = 0;
    while (i < 3 && clean[i] === " ") i++;
    let depth = 0;
    while (depth < MAX_PLAIN_QUOTE_DEPTH && clean[i] === ">" && (i + 1 >= clean.length || /[> \t]/.test(clean[i + 1]))) {
      depth++;
      i++;
      if (clean[i] === " " && clean[i + 1] === ">"
        && (i + 2 >= clean.length || /[> \t]/.test(clean[i + 2]))) {
        i++;
      }
    }
    if (clean[i] === " ") i++;
    return { depth, text: clean.slice(i), inSignature: false };
  }

  function stylePlain(root, text) {
    if (!text.includes(">")) return;
    const doc = root.ownerDocument;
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
      const classified = [];
      let hasQuote = false;
      for (const line of lines) {
        const item = classifyPlainLine(line, inSignature);
        inSignature = item.inSignature;
        if (item.depth > 0) hasQuote = true;
        classified.push(item);
      }
      if (!hasQuote) continue;
      // Keep the same trimming as the plain Reader after classifying from
      // the original indentation, so a code line cannot become a quote.
      if (classified[0].depth === 0) classified[0].text = classified[0].text.trimStart();
      if (classified.at(-1).depth === 0) classified.at(-1).text = classified.at(-1).text.trimEnd();

      const runs = [];
      for (const item of classified) {
        const last = runs.at(-1);
        if (last && last.depth === item.depth) last.lines.push(item.text);
        else runs.push({ depth: item.depth, lines: [item.text] });
      }

      const pieces = doc.createDocumentFragment();
      const stack = [];
      let usedOriginalBlock = false;
      for (const run of runs) {
        while (stack.length > run.depth) stack.pop();
        while (stack.length < run.depth) {
          const quote = doc.createElement("blockquote");
          applyQuoteStyle(quote, stack.length + 1);
          (stack.at(-1) || pieces).append(quote);
          stack.push(quote);
        }
        const target = stack.at(-1) || pieces;
        const joined = run.lines.join("\n");
        if (joined === "") {
          const spacer = doc.createElement("div");
          spacer.className = "reader-quote-spacer";
          spacer.setAttribute("aria-hidden", "true");
          target.append(spacer);
          continue;
        }
        const part = usedOriginalBlock ? doc.createElement(block.tagName) : block.cloneNode(false);
        usedOriginalBlock = true;
        part.textContent = joined;
        target.append(part);
      }
      block.replaceWith(pieces);
    }
  }

  window.morrowReaderQuoteFold = {
    mount(root, plainText) {
      if (plainText === null) styleHtml(root);
      else stylePlain(root, String(plainText || ""));
    },
  };
})();
