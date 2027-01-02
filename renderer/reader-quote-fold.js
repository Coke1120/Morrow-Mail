(function () {
  "use strict";

  const PALETTE_SIZE = 5;
  const MAX_PLAIN_QUOTE_DEPTH = 16;
  const FOLD_MIN_LINES = 12;
  const SKIP_TAGS = new Set(["SCRIPT", "STYLE", "TEMPLATE", "NOSCRIPT"]);
  const BLOCK_LINE_TAGS = new Set([
    "P", "DIV", "LI", "TR", "H1", "H2", "H3", "H4", "H5", "H6",
    "BLOCKQUOTE", "PRE", "DT", "DD", "TABLE", "SECTION", "ARTICLE",
    "HEADER", "FOOTER", "ASIDE",
  ]);
  const REPLACED_SELECTOR = "img, svg, table, video, audio, canvas, iframe, object, embed";
  const SIGNATURE_ATTR_RE = /(?:^|[\s_-])(?:gmail_signature|moz-signature|signature)(?:$|[\s_-])/i;
  const SVG_NS = "http://www.w3.org/2000/svg";
  let foldSeq = 0;

  function makeToggleIcon(doc, expanded) {
    if (!doc || typeof doc.createElementNS !== "function") return null;
    const svg = doc.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", expanded ? "ico ico-collapse-all" : "ico ico-chev-r");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", "13");
    svg.setAttribute("height", "13");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    const poly = doc.createElementNS(SVG_NS, "polyline");
    poly.setAttribute("class", expanded ? "ico-p ico-chev-top" : "ico-p ico-head");
    poly.setAttribute("points", expanded ? "18 15 12 9 6 15" : "6 9 12 15 18 9");
    svg.appendChild(poly);
    return svg;
  }

  function setToggleContent(doc, toggle, folded, lineCount) {
    const label = folded ? `Show quoted history (${lineCount} lines)` : "Hide quoted history";
    const svg = makeToggleIcon(doc, !folded);
    if (svg && doc && typeof doc.createTextNode === "function") {
      toggle.replaceChildren(svg, doc.createTextNode(label));
    } else {
      toggle.textContent = label;
    }
  }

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

  function isSignatureText(text) {
    const cleaned = String(text || "").replace(/^(?:\r?\n)+/, "");
    return /^-- (?:\r?\n|$)|^--\r?\n/.test(cleaned);
  }

  function isSignatureElement(node) {
    if (!node || node.nodeType !== 1) return false;
    const className = typeof node.className === "string" ? node.className : "";
    const id = typeof node.id === "string" ? node.id : "";
    if (SIGNATURE_ATTR_RE.test(className) || SIGNATURE_ATTR_RE.test(id)) return true;
    return isSignatureText(node.textContent || "");
  }

  function isInsignificantAfterQuote(node, root) {
    if (!node) return true;
    if (node.nodeType === 8) return true;
    if (node.nodeType === 3) return !/\S/.test(node.data);
    if (node.nodeType !== 1) return true;
    if (SKIP_TAGS.has(node.tagName) || node.tagName === "BR" || node.tagName === "HR" || node.tagName === "WBR") {
      return true;
    }
    if (node.classList?.contains("reader-quote-spacer")) return true;
    if (isHiddenQuote(node, root)) return true;
    if (isSignatureElement(node)) return true;
    return !/\S/.test(node.textContent || "") && !node.querySelector?.(REPLACED_SELECTOR);
  }

  function isTrailingQuoteNode(node, root) {
    for (let cur = node; cur && cur !== root; cur = cur.parentElement) {
      let seenSignature = false;
      for (let sib = cur.nextSibling; sib; sib = sib.nextSibling) {
        if (seenSignature) continue;
        if (sib.nodeType === 1 && isSignatureElement(sib)) {
          seenSignature = true;
          continue;
        }
        if (sib.nodeType === 3 && isSignatureText(sib.data)) {
          seenSignature = true;
          continue;
        }
        if (!isInsignificantAfterQuote(sib, root)) return false;
      }
    }
    return true;
  }

  function isSpacerBetweenQuotes(node, root) {
    if (!node) return false;
    if (node.nodeType === 8) return true;
    if (node.nodeType === 3) return !/\S/.test(node.data);
    if (node.nodeType !== 1) return false;
    if (node.tagName === "BR" || node.classList?.contains("reader-quote-spacer")) return true;
    return isHiddenQuote(node, root)
      || (!/\S/.test(node.textContent || "") && !node.querySelector?.(REPLACED_SELECTOR));
  }

  function collectTrailingQuoteGroup(root) {
    const topQuotes = Array.from(root.querySelectorAll("blockquote.reader-quote-block")).filter(quote => {
      if (isHiddenQuote(quote, root)) return false;
      if (quote.closest(".reader-quote-history")) return false;
      for (let cur = quote.parentElement; cur && cur !== root; cur = cur.parentElement) {
        if (cur.classList.contains("reader-quote-block")) return false;
      }
      return true;
    });
    if (!topQuotes.length) return null;
    const last = topQuotes[topQuotes.length - 1];
    if (!isTrailingQuoteNode(last, root)) return null;

    const group = [last];
    const between = [];
    for (let prev = last.previousSibling; prev; prev = prev.previousSibling) {
      if (prev.nodeType === 1 && prev.classList.contains("reader-quote-block") && !isHiddenQuote(prev, root)) {
        group.unshift(prev, ...between);
        between.length = 0;
        continue;
      }
      if (isSpacerBetweenQuotes(prev, root)) {
        between.unshift(prev);
        continue;
      }
      break;
    }
    return group;
  }

  function isCodeOnlyQuote(nodes, root) {
    let hasCodeText = false;
    let hasNonCodeText = false;
    let hasNonCodeMedia = false;

    function walk(node, inCode) {
      if (hasNonCodeText || hasNonCodeMedia) return;
      if (node.nodeType === 3) {
        if (/\S/.test(node.data)) {
          if (inCode) hasCodeText = true;
          else hasNonCodeText = true;
        }
        return;
      }
      if (node.nodeType !== 1 || SKIP_TAGS.has(node.tagName) || isHiddenQuote(node, root)) return;
      const nextInCode = inCode || node.tagName === "PRE" || node.tagName === "CODE";
      if (!nextInCode && (node.tagName === "IMG" || node.tagName === "TABLE" || node.tagName === "IFRAME")) {
        hasNonCodeMedia = true;
        return;
      }
      for (const child of node.childNodes) walk(child, nextInCode);
    }

    for (const node of nodes) walk(node, false);
    return hasCodeText && !hasNonCodeText && !hasNonCodeMedia;
  }

  function countQuoteLines(nodes, root) {
    let buffer = "";

    function walk(node) {
      if (node.nodeType === 3) {
        buffer += node.data;
        return;
      }
      if (node.nodeType !== 1 || SKIP_TAGS.has(node.tagName) || isHiddenQuote(node, root)) return;
      if (node.tagName === "BR" || node.tagName === "HR") {
        buffer += "\n";
        return;
      }
      const isBlock = BLOCK_LINE_TAGS.has(node.tagName);
      if (isBlock) buffer += "\n";
      for (const child of node.childNodes) walk(child);
      if (isBlock) buffer += "\n";
    }

    for (const node of nodes) walk(node);
    let count = 0;
    for (const line of buffer.split(/\r?\n/)) {
      if (/\S/.test(line)) count++;
    }
    return count;
  }

  function applyFoldState(wrapper, folded) {
    const isFolded = Boolean(folded);
    const lineCount = Number(wrapper.dataset.quoteLines) || 0;
    const panel = wrapper.querySelector(":scope > [data-quote-panel]") || wrapper.querySelector("[data-quote-panel]");
    const toggle = wrapper.querySelector(":scope > [data-quote-toggle]") || wrapper.querySelector("[data-quote-toggle]");
    wrapper.dataset.quoteFolded = isFolded ? "true" : "false";
    if (panel) panel.hidden = isFolded;
    if (toggle) {
      toggle.setAttribute("aria-expanded", isFolded ? "false" : "true");
      setToggleContent(wrapper.ownerDocument, toggle, isFolded, lineCount);
    }
  }

  function foldTrailingQuotes(root) {
    const group = collectTrailingQuoteGroup(root);
    if (!group || !group.length) return;
    if (isCodeOnlyQuote(group, root)) return;
    const lineCount = countQuoteLines(group, root);
    if (lineCount < FOLD_MIN_LINES) return;

    const doc = root.ownerDocument;
    const panelId = `reader-quote-panel-${++foldSeq}`;
    const wrapper = doc.createElement("div");
    wrapper.className = "reader-quote-history";
    wrapper.dataset.quoteFolded = "true";
    wrapper.dataset.quoteLines = String(lineCount);

    const toggle = doc.createElement("button");
    toggle.type = "button";
    toggle.className = "ghost reader-quote-toggle";
    toggle.dataset.quoteToggle = "";
    toggle.setAttribute("aria-expanded", "false");
    toggle.setAttribute("aria-controls", panelId);
    setToggleContent(doc, toggle, true, lineCount);

    const panel = doc.createElement("div");
    panel.className = "reader-quote-panel";
    panel.id = panelId;
    panel.dataset.quotePanel = "";
    panel.hidden = true;

    group[0].before(wrapper);
    for (const node of group) panel.append(node);
    wrapper.append(toggle, panel);

    const flip = () => applyFoldState(wrapper, wrapper.dataset.quoteFolded !== "true");
    toggle.addEventListener("click", flip);
    toggle.addEventListener("keydown", event => {
      if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return;
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        flip();
      }
    });
  }

  function reveal(node) {
    let cur = node && node.nodeType === 1 ? node : node?.parentElement || null;
    let expanded = false;
    while (cur) {
      if (cur.classList?.contains("reader-quote-history") && cur.dataset.quoteFolded === "true") {
        applyFoldState(cur, false);
        expanded = true;
      }
      cur = cur.parentElement;
    }
    return expanded;
  }

  window.morrowReaderQuoteFold = {
    mount(root, plainText) {
      if (!root) return;
      if (plainText === null) styleHtml(root);
      else stylePlain(root, String(plainText || ""));
      foldTrailingQuotes(root);
    },
    reveal,
  };
})();
