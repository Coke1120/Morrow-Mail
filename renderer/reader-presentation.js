(function () {
  "use strict";

  const widthKey = "morrow.readerComfortableWidth";
  const SVG_NS = "http://www.w3.org/2000/svg";
  let comfortable = false;
  let highContrast = false;
  try { comfortable = localStorage.getItem(widthKey) === "1"; } catch { /* Use the window preference. */ }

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

  function markPlainCommands(body, readPlainText) {
    if (!body.classList.contains("is-plain")) return;
    const paragraphs = readPlainText().split(/\n\s*\n/).filter(part => part.trim());
    for (const paragraph of body.querySelectorAll("p[data-node-id]")) {
      const source = paragraphs[Number(paragraph.dataset.nodeId.slice(1))];
      if (source && source.split(/\r?\n/).every(line => /^(?: {4}|\t)/.test(line))) {
        paragraph.classList.add("reader-command");
      }
    }
  }

  function markDirectProse(container) {
    // HTML mail can put entire paragraphs directly in the body as text, spans and breaks.
    const inlineRuns = [];
    let run = [];
    for (const node of container.childNodes) {
      const display = node.nodeType === 1 ? getComputedStyle(node).display : "";
      const mediaBreak = node.nodeType === 1 && (
        node.matches("pre,table,img") || Boolean(node.querySelector("pre,table,img"))
      );
      const inline = display.startsWith("inline") && !mediaBreak;
      if (!mediaBreak && (node.nodeType === 3 || inline || display === "none")) run.push(node);
      else {
        inlineRuns.push(run);
        run = [];
      }
    }
    inlineRuns.push(run);
    for (const nodes of inlineRuns) {
      if (!nodes.some(node => node.textContent.trim())) continue;
      const wrapper = container.ownerDocument.createElement("span");
      wrapper.className = "reader-prose reader-direct-prose";
      nodes[0].before(wrapper);
      for (const node of nodes) wrapper.appendChild(node);
    }
  }

  function selectionBoundary(node, offset) {
    // Track the child on either side of an element boundary when it moves to a prose wrapper.
    const next = node.childNodes[offset];
    const sibling = next ?? node.childNodes[offset - 1];
    if (!sibling) return () => [node, offset];
    return () => {
      const parent = sibling.parentNode;
      const index = Array.prototype.indexOf.call(parent.childNodes, sibling);
      return [parent, index + (next ? 0 : 1)];
    };
  }

  function preserveSelection(body, update) {
    const selection = body.ownerDocument.getSelection();
    if (!selection || selection.isCollapsed
      || !(body.contains(selection.anchorNode) || body.contains(selection.focusNode))) {
      update();
      return;
    }
    const anchor = selectionBoundary(selection.anchorNode, selection.anchorOffset);
    const focus = selectionBoundary(selection.focusNode, selection.focusOffset);
    update();
    selection.setBaseAndExtent(...anchor(), ...focus());
  }

  function markProse(body, readPlainText) {
    markPlainCommands(body, readPlainText);
    // Detect wide descendants only on demand. A live :has() style selector
    // would also invalidate layout during ordinary opens with the mode off.
    const tags = "p,h1,h2,h3,h4,h5,h6,ul,ol,blockquote,div,center";
    const prose = body.querySelectorAll(`:is(${tags}):not(:has(table,pre,img), table *, pre *, .reader-command)`);
    for (const element of prose) element.classList.add("reader-prose");
    if (body.classList.contains("is-html")) {
      const mixed = body.querySelectorAll(`:is(${tags}):has(table,pre,img):not(table *,pre *)`);
      preserveSelection(body, () => {
        markDirectProse(body);
        for (const container of mixed) markDirectProse(container);
      });
    }
  }

  function applyContrast(body) {
    // The mail sanitizer applies sender !important declarations as inline CSS.
    // Temporarily lower their priority so the Reader palette can take effect.
    const originals = new Map();
    const properties = ["color", "background-color", "background-image"];
    const styled = [...body.querySelectorAll("[style]:not(img)"), body];
    const faded = new Map();
    const saveStyle = element => {
      if (!originals.has(element)) originals.set(element, element.hasAttribute("style") ? element.style.cssText : null);
    };
    for (const element of styled) {
      if (element.style.getPropertyValue("opacity")) {
        const opacity = Number(getComputedStyle(element).opacity);
        if (opacity > 0 && opacity < 1) faded.set(element, opacity);
      }
      for (const property of properties) {
        if (element.style.getPropertyPriority(property) !== "important") continue;
        saveStyle(element);
        element.style.setProperty(property, element.style.getPropertyValue(property));
      }
    }
    if (faded.size) {
      for (const image of body.querySelectorAll("img")) {
        // Keep image opacity when lifting the opacity of a parent shared with text.
        let factor = 1;
        for (let parent = image.parentElement; parent && body.contains(parent); parent = parent.parentElement) {
          factor *= faded.get(parent) ?? 1;
        }
        if (factor === 1) continue;
        saveStyle(image);
        image.style.setProperty("opacity", String(Number(getComputedStyle(image).opacity) * factor), "important");
      }
      for (const element of faded.keys()) {
        saveStyle(element);
        element.style.setProperty("opacity", "1", "important");
      }
    }
    body.classList.add("reader-high-contrast");
    return () => {
      body.classList.remove("reader-high-contrast");
      for (const [element, style] of originals) {
        if (style === null) element.removeAttribute("style");
        else element.style.cssText = style;
      }
    };
  }

  function mount(controls, readPlainText) {
    const doc = controls.ownerDocument;
    const width = doc.createElement("button");
    width.type = "button";
    width.className = "ghost reader-width";
    const labelWidth = () => {
      const svg = makeIcon(doc, "ico-layout", [
        { tag: "rect", part: "ico-frame", attrs: { x: 3, y: 4, width: 18, height: 16, rx: 2 } },
        { tag: "line", part: "ico-divider", attrs: { x1: 9, y1: 4, x2: 9, y2: 20 } },
      ], 14);
      setButtonIconLabel(doc, width, svg, comfortable ? "Original width" : "Comfortable width");
    };
    labelWidth();

    const contrast = doc.createElement("button");
    contrast.type = "button";
    contrast.className = "ghost reader-contrast";
    const eyeIcon = makeIcon(doc, "ico-eye", [
      { tag: "path", part: "ico-frame", attrs: { d: "M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7-10-7-10-7Z" } },
      { tag: "circle", part: "ico-pupil", attrs: { cx: 12, cy: 12, r: 3 } },
    ], 14);
    setButtonIconLabel(doc, contrast, eyeIcon, "High contrast body");
    contrast.setAttribute("aria-pressed", String(highContrast));
    controls.append(width, contrast);

    let body;
    let marked = false;
    let restoreContrast;
    function applyWidth() {
      if (!body) return;
      if (comfortable && !marked) {
        markProse(body, readPlainText);
        marked = true;
      }
      body.classList.toggle("reader-comfortable-width", comfortable);
    }
    width.addEventListener("click", () => {
      comfortable = !comfortable;
      labelWidth();
      try { localStorage.setItem(widthKey, comfortable ? "1" : "0"); } catch { /* Keep the window preference. */ }
      applyWidth();
    });
    contrast.addEventListener("click", () => {
      highContrast = !highContrast;
      contrast.setAttribute("aria-pressed", String(highContrast));
      if (!body) return;
      if (highContrast) restoreContrast = applyContrast(body);
      else {
        restoreContrast?.();
        restoreContrast = undefined;
      }
    });

    return wrapper => {
      restoreContrast?.();
      body = wrapper;
      marked = false;
      applyWidth();
      restoreContrast = highContrast ? applyContrast(body) : undefined;
    };
  }

  window.morrowReaderPresentation = { mount };
})();
