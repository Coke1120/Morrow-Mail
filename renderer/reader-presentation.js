(function () {
  "use strict";

  const widthKey = "morrow.readerComfortableWidth";
  const SVG_NS = "http://www.w3.org/2000/svg";
  const DARK_SURFACE_DEFAULT_LUM = 0.0137; // #1f1f1f
  const DARK_ELEVATED_CARD_BG = "#282a2e";
  const DARK_ELEVATED_CARD_LUM = 0.0226;
  const DARK_PRIMARY_INK = "#f3f4f6";
  const DARK_MUTED_INK = "#d1d5db";
  const MIN_CONTRAST_RATIO = 7.0;
  const TARGET_CONTRAST_RATIO = 7.25;

  const NAMED_COLORS = {
    black: [0, 0, 0, 1],
    white: [255, 255, 255, 1],
    gray: [128, 128, 128, 1],
    grey: [128, 128, 128, 1],
    darkgray: [169, 169, 169, 1],
    darkgrey: [169, 169, 169, 1],
    dimgray: [105, 105, 105, 1],
    dimgrey: [105, 105, 105, 1],
    slategray: [112, 128, 144, 1],
    slategrey: [112, 128, 144, 1],
    darkslategray: [47, 79, 79, 1],
    darkslategrey: [47, 79, 79, 1],
    lightgray: [211, 211, 211, 1],
    lightgrey: [211, 211, 211, 1],
    silver: [192, 192, 192, 1],
    whitesmoke: [245, 245, 245, 1],
    gainsboro: [220, 220, 220, 1],
    snow: [255, 250, 250, 1],
    ivory: [255, 255, 240, 1],
    ghostwhite: [248, 248, 255, 1],
    aliceblue: [240, 248, 255, 1],
    beige: [245, 245, 220, 1],
    linen: [250, 240, 230, 1],
    seashell: [255, 245, 238, 1],
    oldlace: [253, 245, 230, 1],
    floralwhite: [255, 250, 240, 1],
    mintcream: [245, 255, 250, 1],
    azure: [240, 255, 255, 1],
    honeydew: [240, 255, 240, 1],
    lavenderblush: [255, 240, 245, 1],
    red: [255, 0, 0, 1],
    darkred: [139, 0, 0, 1],
    crimson: [220, 20, 60, 1],
    maroon: [128, 0, 0, 1],
    blue: [0, 0, 255, 1],
    darkblue: [0, 0, 139, 1],
    navy: [0, 0, 128, 1],
    mediumblue: [0, 0, 205, 1],
    royalblue: [65, 105, 225, 1],
    midnightblue: [25, 25, 112, 1],
    green: [0, 128, 0, 1],
    darkgreen: [0, 100, 0, 1],
    forestgreen: [34, 139, 34, 1],
    olive: [128, 128, 0, 1],
    teal: [0, 128, 128, 1],
    purple: [128, 0, 128, 1],
    indigo: [75, 0, 130, 1],
    rebeccapurple: [102, 51, 153, 1],
    brown: [165, 42, 42, 1],
    chocolate: [210, 105, 30, 1],
    sienna: [160, 82, 45, 1],
    orange: [255, 165, 0, 1],
    darkorange: [255, 140, 0, 1],
    gold: [255, 215, 0, 1],
    yellow: [255, 255, 0, 1],
    cyan: [0, 255, 255, 1],
    aqua: [0, 255, 255, 1],
    magenta: [255, 0, 255, 1],
    fuchsia: [255, 0, 255, 1],
    pink: [255, 192, 203, 1],
    transparent: [0, 0, 0, 0],
  };

  let comfortable = false;
  let highContrast = false;
  const activeObservers = new Set();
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

  function parseCssColor(raw) {
    const v = String(raw || "").trim().toLowerCase();
    if (!v || v === "inherit" || v === "initial" || v === "unset" || v === "currentcolor") return null;
    if (Object.prototype.hasOwnProperty.call(NAMED_COLORS, v)) return NAMED_COLORS[v];
    if (v[0] === "#") {
      const hex = v.slice(1);
      if (hex.length === 3 || hex.length === 4) {
        const r = parseInt(hex[0] + hex[0], 16);
        const g = parseInt(hex[1] + hex[1], 16);
        const b = parseInt(hex[2] + hex[2], 16);
        const a = hex.length === 4 ? parseInt(hex[3] + hex[3], 16) / 255 : 1;
        return Number.isNaN(r) || Number.isNaN(g) || Number.isNaN(b) || Number.isNaN(a) ? null : [r, g, b, a];
      }
      if (hex.length === 6 || hex.length === 8) {
        const r = parseInt(hex.slice(0, 2), 16);
        const g = parseInt(hex.slice(2, 4), 16);
        const b = parseInt(hex.slice(4, 6), 16);
        const a = hex.length === 8 ? parseInt(hex.slice(6, 8), 16) / 255 : 1;
        return Number.isNaN(r) || Number.isNaN(g) || Number.isNaN(b) || Number.isNaN(a) ? null : [r, g, b, a];
      }
      return null;
    }
    const rgb = v.match(/^rgba?\(\s*([0-9.]+%?)\s*[,\s]\s*([0-9.]+%?)\s*[,\s]\s*([0-9.]+%?)(?:\s*[,/]\s*([0-9.]+%?))?\s*\)$/);
    if (rgb) {
      const chan = t => Math.max(0, Math.min(255, t.endsWith("%") ? Math.round((parseFloat(t) / 100) * 255) : Math.round(parseFloat(t))));
      const a = rgb[4] == null ? 1 : Math.max(0, Math.min(1, rgb[4].endsWith("%") ? parseFloat(rgb[4]) / 100 : parseFloat(rgb[4])));
      return [chan(rgb[1]), chan(rgb[2]), chan(rgb[3]), a];
    }
    const hsl = v.match(/^hsla?\(\s*([-0-9.]+)(?:deg)?\s*[,\s]\s*([0-9.]+)%\s*[,\s]\s*([0-9.]+)%(?:\s*[,/]\s*([0-9.]+%?))?\s*\)$/);
    if (hsl) {
      const h = ((parseFloat(hsl[1]) % 360) + 360) % 360;
      const s = Math.max(0, Math.min(100, parseFloat(hsl[2]))) / 100;
      const l = Math.max(0, Math.min(100, parseFloat(hsl[3]))) / 100;
      const a = hsl[4] == null ? 1 : Math.max(0, Math.min(1, hsl[4].endsWith("%") ? parseFloat(hsl[4]) / 100 : parseFloat(hsl[4])));
      const [r, g, b] = hslToRgb(h, s, l);
      return [r, g, b, a];
    }
    return null;
  }

  function channelLuminance(c) {
    const s = c / 255;
    return s <= 0.04045 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
  }

  function relativeLuminance(r, g, b) {
    return 0.2126 * channelLuminance(r) + 0.7152 * channelLuminance(g) + 0.0722 * channelLuminance(b);
  }

  function contrastRatio(l1, l2) {
    const hi = Math.max(l1, l2);
    const lo = Math.min(l1, l2);
    return (hi + 0.05) / (lo + 0.05);
  }

  function rgbToHsl(r, g, b) {
    const rn = r / 255;
    const gn = g / 255;
    const bn = b / 255;
    const max = Math.max(rn, gn, bn);
    const min = Math.min(rn, gn, bn);
    const d = max - min;
    const l = (max + min) / 2;
    if (d === 0) return [0, 0, l];
    const s = l > 0.5 ? d / (2 - max - min) : d / (max + min);
    let h;
    if (max === rn) h = ((gn - bn) / d + (gn < bn ? 6 : 0)) * 60;
    else if (max === gn) h = ((bn - rn) / d + 2) * 60;
    else h = ((rn - gn) / d + 4) * 60;
    return [h, s, l];
  }

  function hslToRgb(h, s, l) {
    const c = (1 - Math.abs(2 * l - 1)) * s;
    const hp = h / 60;
    const x = c * (1 - Math.abs((hp % 2) - 1));
    let r1 = 0;
    let g1 = 0;
    let b1 = 0;
    if (hp >= 0 && hp < 1) { r1 = c; g1 = x; }
    else if (hp < 2) { r1 = x; g1 = c; }
    else if (hp < 3) { g1 = c; b1 = x; }
    else if (hp < 4) { g1 = x; b1 = c; }
    else if (hp < 5) { r1 = x; b1 = c; }
    else { r1 = c; b1 = x; }
    const m = l - c / 2;
    return [
      Math.round((r1 + m) * 255),
      Math.round((g1 + m) * 255),
      Math.round((b1 + m) * 255),
    ];
  }

  function liftTextColorForDark(rgba, bgLum) {
    const [r, g, b, a] = rgba;
    if (a <= 0.05) return null;
    const lum = relativeLuminance(r, g, b);
    if (contrastRatio(lum, bgLum) >= MIN_CONTRAST_RATIO) return null;
    const chroma = Math.max(r, g, b) - Math.min(r, g, b);
    const [h, s, l] = rgbToHsl(r, g, b);
    if (chroma <= 28 || s < 0.14) {
      return lum < 0.08 ? DARK_PRIMARY_INK : DARK_MUTED_INK;
    }
    const targetSat = Math.min(Math.max(s, 0.48), 0.88);
    let lo = Math.max(l, 0.52);
    let hi = 0.96;
    for (let i = 0; i < 12; i += 1) {
      const mid = (lo + hi) / 2;
      const [mr, mg, mb] = hslToRgb(h, targetSat, mid);
      if (contrastRatio(relativeLuminance(mr, mg, mb), bgLum) >= TARGET_CONTRAST_RATIO) hi = mid;
      else lo = mid;
    }
    const [lr, lg, lb] = hslToRgb(h, targetSat, hi);
    return `rgb(${lr}, ${lg}, ${lb})`;
  }

  function isAppDark(doc) {
    const root = doc && doc.documentElement;
    if (!root) return false;
    return (root.dataset && root.dataset.theme === "dark") || root.getAttribute("data-theme") === "dark";
  }

  function resolveDarkSurfaceLum(body) {
    try {
      const win = body.ownerDocument && body.ownerDocument.defaultView;
      if (win && typeof win.getComputedStyle === "function") {
        const parsed = parseCssColor(win.getComputedStyle(body).backgroundColor);
        if (parsed && parsed[3] > 0.5) {
          const lum = relativeLuminance(parsed[0], parsed[1], parsed[2]);
          if (lum < 0.15) return lum;
        }
      }
    } catch { /* Fallback to dark paper token luminance. */ }
    return DARK_SURFACE_DEFAULT_LUM;
  }

  function applyDarkSurfaceAdaptation(body, isStyledOverride) {
    const saved = new Map();
    const bgLum = resolveDarkSurfaceLum(body);
    const preservedLightBgs = new WeakSet();
    const elevatedDarkBgs = new WeakSet();

    const record = el => {
      let entry = saved.get(el);
      if (!entry) {
        entry = {
          colorChanged: false,
          hadColor: false,
          origColor: "",
          origColorPriority: "",
          bgChanged: false,
          hadBg: false,
          origBg: "",
          origBgPriority: "",
        };
        saved.set(el, entry);
      }
      return entry;
    };

    const setBg = (el, nextBg) => {
      const entry = record(el);
      if (!entry.bgChanged) {
        const orig = el.style.getPropertyValue("background-color");
        entry.bgChanged = true;
        entry.hadBg = Boolean(orig);
        entry.origBg = orig;
        entry.origBgPriority = el.style.getPropertyPriority("background-color");
        if (el.dataset) el.dataset.morrowOrigBg = orig;
      }
      el.style.setProperty("background-color", nextBg);
    };

    const setColor = (el, nextColor) => {
      const entry = record(el);
      if (!entry.colorChanged) {
        const orig = el.style.getPropertyValue("color");
        entry.colorChanged = true;
        entry.hadColor = Boolean(orig);
        entry.origColor = orig;
        entry.origColorPriority = el.style.getPropertyPriority("color");
        if (el.dataset) el.dataset.morrowOrigColor = orig;
      }
      el.style.setProperty("color", nextColor);
    };

    const elements = [body, ...body.querySelectorAll("*")];
    for (let i = 0; i < elements.length; i += 1) {
      const el = elements[i];
      if (!el || el.tagName === "IMG" || (el.classList && el.classList.contains("mail-image-hold"))) continue;

      const inlineBg = el.style ? el.style.getPropertyValue("background-color") : "";
      const attrBg = !inlineBg && typeof el.getAttribute === "function" ? el.getAttribute("bgcolor") : "";
      const rawBg = inlineBg || attrBg;
      if (rawBg) {
        const parsedBg = parseCssColor(rawBg);
        if (parsedBg && parsedBg[3] > 0.05) {
          const [r, g, b] = parsedBg;
          const lum = relativeLuminance(r, g, b);
          const chroma = Math.max(r, g, b) - Math.min(r, g, b);
          const isNeutralLight = chroma <= 28 && lum >= (isStyledOverride ? 0.62 : 0.85);
          if (isNeutralLight) {
            if (el !== body && isStyledOverride && lum < 0.94) {
              setBg(el, DARK_ELEVATED_CARD_BG);
              elevatedDarkBgs.add(el);
            } else {
              setBg(el, "transparent");
            }
          } else if (el !== body && lum > 0.35 && parsedBg[3] >= 0.5) {
            preservedLightBgs.add(el);
          }
        }
      }
    }

    const effectiveSurfaceState = el => {
      for (let cur = el; cur && cur !== body; cur = cur.parentElement) {
        if (preservedLightBgs.has(cur)) return "preserved-light";
        if (elevatedDarkBgs.has(cur)) return "elevated-dark";
      }
      return "dark";
    };

    const hasPreservedLightAncestor = el => {
      for (let cur = el.parentElement; cur && cur !== body; cur = cur.parentElement) {
        if (preservedLightBgs.has(cur)) return true;
      }
      return false;
    };

    for (let i = 0; i < elements.length; i += 1) {
      const el = elements[i];
      if (!el || el.tagName === "IMG" || (el.classList && el.classList.contains("mail-image-hold"))) continue;

      const inlineColor = el.style ? el.style.getPropertyValue("color") : "";
      const attrColor = !inlineColor && el.tagName === "FONT" && typeof el.getAttribute === "function"
        ? el.getAttribute("color")
        : "";
      const rawColor = inlineColor || attrColor;
      const surface = effectiveSurfaceState(el);
      if (surface === "preserved-light") {
        if (!rawColor) {
          if (el.tagName === "A") setColor(el, "#1a56c4");
          else if (preservedLightBgs.has(el)) setColor(el, "#1c1c1c");
        }
        continue;
      }
      if (!rawColor) {
        if (elevatedDarkBgs.has(el) && hasPreservedLightAncestor(el) && el.tagName !== "A") {
          setColor(el, DARK_PRIMARY_INK);
        }
        continue;
      }

      const parsedColor = parseCssColor(rawColor);
      if (!parsedColor) continue;
      const targetBgLum = surface === "elevated-dark" ? DARK_ELEVATED_CARD_LUM : bgLum;
      const lifted = liftTextColorForDark(parsedColor, targetBgLum);
      if (lifted) setColor(el, lifted);
    }

    return () => {
      for (const [el, entry] of saved) {
        if (entry.colorChanged) {
          if (entry.hadColor) el.style.setProperty("color", entry.origColor, entry.origColorPriority);
          else el.style.removeProperty("color");
          if (el.dataset) delete el.dataset.morrowOrigColor;
        }
        if (entry.bgChanged) {
          if (entry.hadBg) el.style.setProperty("background-color", entry.origBg, entry.origBgPriority);
          else el.style.removeProperty("background-color");
          if (el.dataset) delete el.dataset.morrowOrigBg;
        }
      }
      saved.clear();
    };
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

  function pruneDisconnectedObservers() {
    for (const entry of activeObservers) {
      if (!entry.controls.isConnected) {
        entry.observer.disconnect();
        activeObservers.delete(entry);
      }
    }
  }

  function makeSunIcon(doc) {
    return makeIcon(doc, "ico-sun", [
      { tag: "circle", part: "ico-core", attrs: { cx: 12, cy: 12, r: 4 } },
      { tag: "path", part: "ico-rays", attrs: { d: "M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" } },
    ], 14);
  }

  function makeMoonIcon(doc) {
    return makeIcon(doc, "ico-moon", [
      { tag: "path", part: "ico-body", attrs: { d: "M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79Z" } },
    ], 14);
  }

  function mount(controls, readPlainText) {
    pruneDisconnectedObservers();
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

    const paperTheme = doc.createElement("button");
    paperTheme.type = "button";
    paperTheme.className = "ghost reader-paper-theme";
    paperTheme.hidden = true;
    paperTheme.setAttribute("aria-pressed", "false");
    setButtonIconLabel(doc, paperTheme, makeSunIcon(doc), "Light email");
    // Preserve active text selection inside the email body on pointer click.
    paperTheme.addEventListener("mousedown", event => {
      event.preventDefault();
    });

    controls.append(width, contrast, paperTheme);

    let body;
    let marked = false;
    let restoreContrast;
    let restoreDarkSurface;
    let paperOverride = null;

    function surfaceDefaultDark(wrapper) {
      if (!wrapper || !wrapper.classList.contains("is-html")) return false;
      const surface = wrapper.dataset && wrapper.dataset.mailSurface;
      return surface === "plain-html";
    }

    function syncPaperTheme() {
      restoreDarkSurface?.();
      restoreDarkSurface = undefined;
      const htmlBody = Boolean(body && body.classList.contains("is-html"));
      const appDark = isAppDark(doc);
      if (!htmlBody || !appDark) {
        paperTheme.hidden = true;
        paperTheme.setAttribute("aria-pressed", "false");
        if (body && body.dataset && !appDark) delete body.dataset.mailPaperOverride;
        return;
      }
      const defaultDark = surfaceDefaultDark(body);
      const effectiveDark = paperOverride === "dark" ? true : paperOverride === "light" ? false : defaultDark;
      const overridden = effectiveDark !== defaultDark;
      if (body.dataset) {
        if (paperOverride === "light" || paperOverride === "dark") body.dataset.mailPaperOverride = paperOverride;
        else delete body.dataset.mailPaperOverride;
      }
      paperTheme.hidden = false;
      paperTheme.setAttribute("aria-pressed", String(overridden));
      const label = effectiveDark ? "Light email" : "Dark email";
      const icon = effectiveDark ? makeSunIcon(doc) : makeMoonIcon(doc);
      setButtonIconLabel(doc, paperTheme, icon, label);
      if (effectiveDark && !highContrast) {
        restoreDarkSurface = applyDarkSurfaceAdaptation(body, !defaultDark);
      }
    }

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
      if (highContrast) {
        restoreDarkSurface?.();
        restoreDarkSurface = undefined;
        restoreContrast = applyContrast(body);
      } else {
        restoreContrast?.();
        restoreContrast = undefined;
        syncPaperTheme();
      }
    });

    paperTheme.addEventListener("click", () => {
      if (!body || !body.classList.contains("is-html") || !isAppDark(doc)) return;
      const defaultDark = surfaceDefaultDark(body);
      const currentDark = paperOverride === "dark" ? true : paperOverride === "light" ? false : defaultDark;
      paperOverride = currentDark ? "light" : "dark";
      syncPaperTheme();
    });

    const ObserverCtor = doc.defaultView && doc.defaultView.MutationObserver;
    if (typeof ObserverCtor === "function" && doc.documentElement) {
      let observerEntry = null;
      const observer = new ObserverCtor(() => {
        if (!controls.isConnected) {
          observer.disconnect();
          if (observerEntry) activeObservers.delete(observerEntry);
          return;
        }
        if (body) {
          if (highContrast) {
            restoreContrast?.();
            restoreContrast = undefined;
            syncPaperTheme();
            restoreContrast = applyContrast(body);
          } else {
            syncPaperTheme();
          }
        }
      });
      observer.observe(doc.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
      observerEntry = { controls, observer };
      activeObservers.add(observerEntry);
    }

    return wrapper => {
      restoreContrast?.();
      restoreContrast = undefined;
      restoreDarkSurface?.();
      restoreDarkSurface = undefined;
      body = wrapper;
      marked = false;
      paperOverride = null;
      applyWidth();
      syncPaperTheme();
      if (highContrast && body) {
        restoreDarkSurface?.();
        restoreDarkSurface = undefined;
        restoreContrast = applyContrast(body);
      }
    };
  }

  window.morrowReaderPresentation = { mount };
})();
