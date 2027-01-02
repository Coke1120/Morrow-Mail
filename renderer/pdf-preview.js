import { getDocument, PDFWorker } from "pdfjs-dist/build/pdf.mjs";
import { WorkerMessageHandler } from "pdfjs-dist/build/pdf.worker.mjs";

// file:// origins make PDF.js wrap its module worker in a blob URL. This CSP
// does not allow that, so the worker runs on the main thread instead.
globalThis.pdfjsWorker = { WorkerMessageHandler };

let sharedWorker = null;
let previewChain = Promise.resolve();

function previewWorker() {
  if (!sharedWorker || sharedWorker.destroyed) sharedWorker = new PDFWorker();
  return sharedWorker;
}

function yieldToMainThread() {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function pdfAssetUrl(path) {
  return new URL(path, window.location.href).href;
}

// Fit the page to the stage width. bitmapWidth/bitmapHeight are the canvas
// pixels; CSS then shows that bitmap at cssWidth so one page is not a thin strip.
function pdfPreviewBitmap(pageWidth, pageHeight, cssWidth, pixelRatio) {
  const pw = Math.max(1, Number(pageWidth) || 1);
  const ph = Math.max(1, Number(pageHeight) || 1);
  const width = Math.max(1, Number(cssWidth) || 1);
  let ratio = Number(pixelRatio);
  if (!Number.isFinite(ratio) || ratio < 1) ratio = 1;
  if (ratio > 2) ratio = 2;
  let bitmapWidth = Math.max(1, Math.round(width * ratio));
  let bitmapHeight = Math.max(1, Math.round(ph * (width / pw) * ratio));
  const maxEdge = 4096;
  const edge = Math.max(bitmapWidth, bitmapHeight);
  if (edge > maxEdge) {
    const shrink = maxEdge / edge;
    bitmapWidth = Math.max(1, Math.round(bitmapWidth * shrink));
    bitmapHeight = Math.max(1, Math.round(bitmapHeight * shrink));
  }
  return { bitmapWidth, bitmapHeight };
}

const SVG_NS = "http://www.w3.org/2000/svg";

function createPdfIcon(className, parts) {
  if (typeof document === "undefined" || typeof document.createElementNS !== "function") return null;
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("class", "ico " + className);
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("width", "15");
  svg.setAttribute("height", "15");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "2");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  for (const [tag, attrs] of parts) {
    const node = document.createElementNS(SVG_NS, tag);
    for (const [key, val] of Object.entries(attrs)) {
      node.setAttribute(key, String(val));
    }
    svg.appendChild(node);
  }
  return svg;
}

function readHorizontalPadding(pages) {
  const style = getComputedStyle(pages);
  return (parseFloat(style.paddingLeft) || 0) + (parseFloat(style.paddingRight) || 0);
}

function contentWidth(pages, cachedPadding) {
  const pad = cachedPadding === null || cachedPadding === undefined ? readHorizontalPadding(pages) : cachedPadding;
  return Math.max(0, pages.clientWidth - pad);
}

function extractObservedContentWidth(records, pages, stage) {
  if (!Array.isArray(records) || !records.length) return null;
  let fallback = null;
  for (const record of records) {
    if (!record) continue;
    const isPages = record.target === pages;
    if (!isPages && !(record.target === stage && pages === stage)) continue;
    const box = Array.isArray(record.contentBoxSize) ? record.contentBoxSize[0] : record.contentBoxSize;
    const inlineSize = box && Number.isFinite(box.inlineSize) ? box.inlineSize : null;
    const rectWidth = record.contentRect && Number.isFinite(record.contentRect.width) ? record.contentRect.width : null;
    const width = inlineSize !== null && inlineSize >= 2 ? inlineSize : (rectWidth !== null && rectWidth >= 2 ? rectWidth : null);
    if (width !== null) {
      if (isPages) return width;
      fallback = width;
    }
  }
  return fallback;
}

function isCancelled(error) {
  const name = error && error.name;
  return name === "RenderingCancelledException" || name === "AbortException";
}

function placeholderSize(base) {
  const size = pdfPreviewBitmap(base.width, base.height, 8, 1);
  return { width: size.bitmapWidth, height: size.bitmapHeight };
}

function mountPdfPreviewControls({ stage, total, entries, getEntry, readText, queuePaint, rotate, isClosed }) {
  const control = (tag, text, label) => {
    const node = document.createElement(tag);
    if (text) node.textContent = text;
    if (label) node.setAttribute("aria-label", label);
    return node;
  };
  const button = (text, label, type = "button") => {
    const node = control("button", text, label);
    node.type = type;
    node.className = "ghost";
    return node;
  };
  const iconButton = (fallbackText, label, iconClass, parts) => {
    const svg = createPdfIcon(iconClass, parts);
    const node = button(svg ? "" : fallbackText, label);
    if (svg) node.appendChild(svg);
    return node;
  };
  const toolbar = control("div", "", "PDF preview controls");
  toolbar.className = "pdf-preview-controls";
  toolbar.setAttribute("role", "group");
  toolbar.addEventListener("keydown", event => {
    if (event.key !== "Escape" || event.isComposing || event.keyCode === 229 || event.defaultPrevented) return;
    const dialog = stage.closest("dialog");
    if (!dialog) return;
    event.preventDefault();
    const closeButton = typeof dialog.querySelector === "function" ? dialog.querySelector("#attachment-preview-close") : null;
    if (closeButton && !closeButton.disabled) {
      closeButton.click();
      return;
    }
    if (typeof Event === "function" && typeof dialog.dispatchEvent === "function") {
      const cancelEvent = new Event("cancel", { bubbles: false, cancelable: true });
      if (dialog.dispatchEvent(cancelEvent)) dialog.close();
      return;
    }
    dialog.close();
  });
  const navigation = control("form");
  const pageInput = control("input", "", "PDF page number");
  pageInput.inputMode = "numeric";
  pageInput.value = "1";
  pageInput.size = 3;
  const previous = iconButton("‹", "Previous PDF match", "ico-chev-l", [
    ["polyline", { class: "ico-p ico-head", points: "15 18 9 12 15 6" }],
  ]);
  const next = iconButton("›", "Next PDF match", "ico-chev-r", [
    ["polyline", { class: "ico-p ico-head", points: "9 18 15 12 9 6" }],
  ]);
  const left = iconButton("↶", "Rotate current PDF page counterclockwise", "ico-rotate-ccw", [
    ["path", { class: "ico-p", d: "M3 12a9 9 0 1 0 3-6.7L3 8" }],
    ["polyline", { class: "ico-p", points: "3 3 3 8 8 8" }],
  ]);
  const right = iconButton("↷", "Rotate current PDF page clockwise", "ico-rotate-cw", [
    ["path", { class: "ico-p", d: "M21 12a9 9 0 1 1-3-6.7L21 8" }],
    ["polyline", { class: "ico-p", points: "21 3 21 8 16 8" }],
  ]);
  for (const action of [previous, next, left, right]) action.title = action.getAttribute("aria-label");
  navigation.append(pageInput, control("span", "of " + total), button("Go", "Go to PDF page", "submit"), left, right);
  const search = control("form", "", "Find in PDF");
  const query = control("input", "", "Find embedded PDF text");
  query.type = "search";
  query.placeholder = "Find in PDF";
  query.maxLength = 200;
  query.size = 16;
  search.append(query, button("Find", "Find in PDF", "submit"), previous, next);
  const notice = control("p");
  notice.className = "sr";
  notice.setAttribute("role", "status");
  const result = control("p");
  result.className = "hint pdf-preview-result";
  result.setAttribute("role", "status");
  result.hidden = true;
  const excerpt = control("p");
  excerpt.className = "hint pdf-preview-result";
  excerpt.hidden = true;
  toolbar.append(navigation, search, notice, result, excerpt);
  stage.before(toolbar);

  let navigationId = 0;
  let anchoredNavigationId = 0;
  let expectedScrollTop = null;
  let findId = 0;
  let scrollFrame = 0;
  let matches = [];
  let currentMatch = -1;
  let progress = "";
  let selectedEntry;
  previous.disabled = next.disabled = true;
  const clearAnchor = () => {
    anchoredNavigationId = 0;
    expectedScrollTop = null;
  };
  const currentPage = () => {
    if (selectedEntry && anchoredNavigationId === navigationId) return selectedEntry;
    if (selectedEntry && selectedEntry.slot.offsetTop < stage.scrollTop + stage.clientHeight
        && selectedEntry.slot.offsetTop + selectedEntry.slot.offsetHeight > stage.scrollTop) return selectedEntry;
    selectedEntry = null;
    // The page slots are ordered even when a jump loads one early.
    let low = 0, high = entries.length - 1;
    while (low < high) {
      const mid = Math.ceil((low + high) / 2);
      if (entries[mid].slot.offsetTop <= stage.scrollTop + 16) low = mid;
      else high = mid - 1;
    }
    return entries[low];
  };
  const updatePage = () => {
    const entry = currentPage();
    left.disabled = right.disabled = !entry.page;
    if (document.activeElement !== pageInput) pageInput.value = String(entry.pageNumber);
  };
  const scrolled = () => {
    if (expectedScrollTop !== null && Math.abs(stage.scrollTop - expectedScrollTop) > 2) {
      clearAnchor();
      selectedEntry = null;
    }
    if (scrollFrame) return;
    scrollFrame = requestAnimationFrame(() => {
      scrollFrame = 0;
      if (!isClosed()) updatePage();
    });
  };
  const scrollKeys = new Set(["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " "]);
  const onUserScrollIntent = () => {
    clearAnchor();
    selectedEntry = null;
  };
  const onStageKeyDown = event => {
    if (scrollKeys.has(event.key)) onUserScrollIntent();
  };
  stage.addEventListener("scroll", scrolled, { passive: true });
  stage.addEventListener("wheel", onUserScrollIntent, { passive: true });
  stage.addEventListener("pointerdown", onUserScrollIntent, { passive: true });
  stage.addEventListener("touchstart", onUserScrollIntent, { passive: true });
  stage.addEventListener("keydown", onStageKeyDown);
  const align = entry => {
    stage.scrollTop = entry.slot.offsetTop;
    expectedScrollTop = stage.scrollTop;
  };
  const syncAlignment = () => {
    if (isClosed() || !selectedEntry || anchoredNavigationId !== navigationId) return;
    if (expectedScrollTop !== null && Math.abs(stage.scrollTop - expectedScrollTop) > 2) {
      clearAnchor();
      selectedEntry = null;
      return;
    }
    align(selectedEntry);
    updatePage();
  };
  async function go(pageNumber, delta = 0) {
    const id = ++navigationId;
    clearAnchor();
    const entry = await getEntry(pageNumber);
    if (!entry || isClosed() || id !== navigationId) return;
    selectedEntry = entry;
    anchoredNavigationId = id;
    if (delta && entry.page) rotate(entry, delta);
    align(entry);
    if (document.activeElement !== pageInput) pageInput.value = String(pageNumber);
    if (entry.page) {
      entry.visible = true;
      entry.dropped = false;
      await queuePaint(entry);
      if (!isClosed() && !entry.dropped) void readText(entry);
    }
    if (isClosed() || id !== navigationId) return;
    if (anchoredNavigationId === id) {
      align(entry);
      pageInput.value = String(pageNumber);
    }
    updatePage();
    notice.textContent = !entry.page || entry.error
      ? "Page " + pageNumber + " could not be previewed."
      : "Page " + pageNumber + " of " + total + (delta ? " rotated." : ".");
  }
  navigation.addEventListener("submit", event => {
    event.preventDefault();
    const value = pageInput.value.trim();
    const pageNumber = Number(value);
    if (!/^[0-9]+$/u.test(value) || !Number.isSafeInteger(pageNumber) || pageNumber < 1 || pageNumber > total) {
      pageInput.setAttribute("aria-invalid", "true");
      result.hidden = false;
      result.textContent = "Enter a page number from 1 to " + total + ".";
      return;
    }
    pageInput.removeAttribute("aria-invalid");
    if (result.textContent.startsWith("Enter a page number")) {
      result.textContent = progress;
      result.hidden = !progress;
    }
    void go(pageNumber);
  });
  left.addEventListener("click", () => { void go(currentPage().pageNumber, -90); });
  right.addEventListener("click", () => { void go(currentPage().pageNumber, 90); });

  function showMatch(index) {
    currentMatch = (index + matches.length) % matches.length;
    const { pageNumber, before, match, after } = matches[currentMatch];
    result.textContent = "Match " + (currentMatch + 1) + " of " + matches.length + " on page " + pageNumber + ". " + progress;
    excerpt.replaceChildren(before, control("mark", match), after);
    excerpt.hidden = false;
    void go(pageNumber);
  }
  previous.addEventListener("click", () => showMatch(currentMatch - 1));
  next.addEventListener("click", () => showMatch(currentMatch + 1));
  query.addEventListener("input", () => {
    ++findId;
    ++navigationId;
    clearAnchor();
    progress = "";
    result.hidden = excerpt.hidden = true;
    previous.disabled = next.disabled = true;
  });
  const readFlatText = entry => {
    if (!entry || isClosed()) return Promise.resolve(null);
    entry.flatTextPromise ??= readText(entry).then(text => {
      if (text === null) return null;
      return text ? text.normalize("NFC").replace(/\s+/gu, " ") : "";
    });
    return entry.flatTextPromise;
  };
  const nonAscii = /[^\x00-\x7F]/;
  const toAsciiLower = text => (!nonAscii.test(text)
    ? text.toLowerCase()
    : text.replace(/[A-Z\u212a\u017f]/g, ch => (
      ch === "\u212a" ? "k" : ch === "\u017f" ? "s" : ch.toLowerCase()
    )));
  search.addEventListener("submit", async event => {
    event.preventDefault();
    const id = ++findId;
    matches = [];
    currentMatch = -1;
    previous.disabled = next.disabled = true;
    result.hidden = false;
    excerpt.hidden = true;
    const value = query.value.normalize("NFC").trim().replace(/\s+/gu, " ");
    if (!value) {
      result.textContent = "Enter text to find in this PDF.";
      return;
    }
    const isAsciiQuery = !nonAscii.test(value);
    const lowerValue = isAsciiQuery ? value.toLowerCase() : "";
    const pattern = isAsciiQuery ? null : new RegExp(value.replace(/[.*+?^${}()|[\]\\]/gu, "\\$&"), "giu");
    const limit = 500;
    const batchSize = 4;
    let checked = 0, empty = 0, failed = 0;
    let sliceStart = typeof performance !== "undefined" ? performance.now() : Date.now();
    result.textContent = "Checking embedded PDF text…";
    for (let start = 1; start <= total && matches.length < limit; start += batchSize) {
      if (isClosed() || id !== findId) return;
      const batchNumbers = [];
      for (let offset = 0; offset < batchSize && start + offset <= total; offset++) {
        batchNumbers.push(start + offset);
      }
      const batch = await Promise.all(batchNumbers.map(async number => {
        const entry = await getEntry(number);
        const flat = await readFlatText(entry);
        return { number, entry, flat };
      }));
      if (isClosed() || id !== findId) return;
      for (const { number, entry, flat } of batch) {
        if (matches.length >= limit) break;
        checked++;
        if (flat === null) failed++;
        else if (!flat) empty++;
        else if (isAsciiQuery) {
          const haystack = entry.flatAsciiLower ??= toAsciiLower(flat);
          const needleLen = lowerValue.length;
          let pos = 0;
          while ((pos = haystack.indexOf(lowerValue, pos)) !== -1) {
            const end = pos + needleLen;
            matches.push({ pageNumber: number, before: flat.slice(Math.max(0, pos - 36), pos),
              match: flat.slice(pos, end), after: flat.slice(end, end + 36) });
            if (matches.length === limit) break;
            pos = end;
          }
        } else {
          for (const match of flat.matchAll(pattern)) {
            const startAt = match.index, endAt = startAt + match[0].length;
            matches.push({ pageNumber: number, before: flat.slice(Math.max(0, startAt - 36), startAt),
              match: match[0], after: flat.slice(endAt, endAt + 36) });
            if (matches.length === limit) break;
          }
        }
      }
      const now = typeof performance !== "undefined" ? performance.now() : Date.now();
      if (now - sliceStart >= 8 && start + batchSize <= total && matches.length < limit) {
        await new Promise(resolve => setTimeout(resolve, 0));
        if (isClosed() || id !== findId) return;
        sliceStart = typeof performance !== "undefined" ? performance.now() : Date.now();
      }
    }
    progress = "Checked " + checked + " of " + total + " pages."
      + (empty ? " No embedded text on " + empty + " page(s)." : "")
      + (failed ? " Text unavailable on " + failed + " page(s)." : "")
      + (matches.length === limit ? " Showing up to " + limit + " matches." : "");
    previous.disabled = next.disabled = matches.length < 2;
    if (matches.length) showMatch(0);
    else result.textContent = "No matches. " + progress;
  });
  return {
    dispose() {
      if (scrollFrame) cancelAnimationFrame(scrollFrame);
      clearAnchor();
      stage.removeEventListener("scroll", scrolled);
      stage.removeEventListener("wheel", onUserScrollIntent);
      stage.removeEventListener("pointerdown", onUserScrollIntent);
      stage.removeEventListener("touchstart", onUserScrollIntent);
      stage.removeEventListener("keydown", onStageKeyDown);
      toolbar.remove();
    },
    syncAlignment,
  };
}

async function renderPdfPages(options) {
  const pages = options && options.pages;
  const stage = options && options.stage;
  const signal = options && options.signal;
  if (!pages || !stage) throw new Error("PDF preview is unavailable.");
  if (signal && signal.aborted) return;
  let releaseChain = () => {};
  const gate = new Promise((resolve) => {
    releaseChain = resolve;
  });
  const previous = previewChain;
  previewChain = gate;
  let task = null;
  let observer = null;
  let resize = null;
  let resizeTimer = null;
  let disposeControls;
  let syncAlignment = () => {};
  let settled = false;
  let armed = false;
  let ownedBusy = null;
  let cachedContentWidth = 0;
  let cachedHorizontalPadding = null;
  let lastResizeWidth = 0;
  let readyForResizeRepaint = false;
  const entries = [];
  let paintChain = Promise.resolve();
  let paintInFlight = false;
  let paintsCompleted = 0;

  const removeStageBusy = () => {
    if (ownedBusy) {
      ownedBusy.remove();
      ownedBusy = null;
    }
  };
  const mountStageBusy = () => {
    if (ownedBusy || settled || (signal && signal.aborted)) return;
    const existing = typeof stage.querySelector === "function" ? stage.querySelector(".stage-busy") : null;
    if (existing && !existing.hidden) return;
    if (typeof stage.appendChild !== "function") return;
    const overlay = document.createElement("div");
    overlay.className = "stage-busy pdf-preview-busy";
    overlay.setAttribute("role", "status");
    overlay.setAttribute("aria-live", "polite");
    const spin = document.createElement("div");
    spin.className = "page-busy-spin stage-busy-spin";
    spin.setAttribute("aria-hidden", "true");
    const label = document.createElement("p");
    label.className = "page-busy-label stage-busy-label";
    label.textContent = "Rendering PDF…";
    overlay.append(spin, label);
    stage.appendChild(overlay);
    ownedBusy = overlay;
  };
  const measureContentWidth = (force = false) => {
    if (!force && cachedContentWidth >= 2) return cachedContentWidth;
    if (force || cachedHorizontalPadding === null) {
      cachedHorizontalPadding = readHorizontalPadding(pages);
    }
    const width = contentWidth(pages, cachedHorizontalPadding);
    cachedContentWidth = width >= 2 ? width : 0;
    return width;
  };
  const onPreAbort = () => {
    removeStageBusy();
    pages.removeAttribute("aria-busy");
  };

  pages.setAttribute("aria-busy", "true");
  mountStageBusy();
  if (signal) signal.addEventListener("abort", onPreAbort, { once: true });

  const shutdown = () => {
    if (settled) return;
    settled = true;
    if (signal) {
      signal.removeEventListener("abort", onPreAbort);
      signal.removeEventListener("abort", shutdown);
    }
    syncAlignment = () => {};
    if (resizeTimer) {
      clearTimeout(resizeTimer);
      resizeTimer = null;
    }
    if (observer) {
      observer.disconnect();
      observer = null;
    }
    if (resize) {
      resize.disconnect();
      resize = null;
    }
    disposeControls?.();
    removeStageBusy();
    pages.removeAttribute("aria-busy");
    for (const entry of entries) {
      entry.dropped = true;
      entry.painted = false;
      if (entry.renderTask) {
        try { entry.renderTask.cancel(); } catch { /* already finished */ }
        entry.renderTask = null;
      }
      if (entry.canvas) {
        entry.canvas.width = 0;
        entry.canvas.height = 0;
      }
    }
    const done = task ? task.destroy().catch(() => {}) : Promise.resolve();
    done.finally(releaseChain);
  };
  const enqueue = (fn) => {
    const run = paintChain.then(async () => {
      if (paintsCompleted > 0) await yieldToMainThread();
      if (settled || (signal && signal.aborted)) return;
      paintInFlight = true;
      try {
        return await fn();
      } finally {
        paintInFlight = false;
        paintsCompleted += 1;
      }
    }, async () => {
      if (paintsCompleted > 0) await yieldToMainThread();
      if (settled || (signal && signal.aborted)) return;
      paintInFlight = true;
      try {
        return await fn();
      } finally {
        paintInFlight = false;
        paintsCompleted += 1;
      }
    });
    paintChain = run.then(() => {}, () => {});
    return run;
  };
  try {
    await previous;
    if (signal && signal.aborted) return;
    const bytes = options.data instanceof Uint8Array ? options.data.slice() : new Uint8Array(options.data || 0);
    task = getDocument({
      data: bytes,
      worker: previewWorker(),
      isEvalSupported: false,
      disableFontFace: true,
      useSystemFonts: false,
      useWorkerFetch: false,
      cMapUrl: pdfAssetUrl("vendor/pdfjs/cmaps/"),
      cMapPacked: true,
      standardFontDataUrl: pdfAssetUrl("vendor/pdfjs/standard_fonts/"),
      verbosity: 0,
    });
    if (signal) signal.addEventListener("abort", shutdown, { once: true });
    armed = true;
    const pdf = await task.promise;
    if (settled || (signal && signal.aborted)) return;
    const total = pdf.numPages;
    if (!total) {
      const error = new Error("This PDF has no pages.");
      error.name = "InvalidPDFException";
      throw error;
    }
    pages.replaceChildren();
    pages.setAttribute("aria-busy", "true");
    const bySlot = new WeakMap();

    const makeEntry = (page, pageNumber) => {
      const rotation = page?.rotate || 0;
      const base = page?.getViewport({ scale: 1, rotation }) || { width: 595, height: 842 };
      const slot = document.createElement("div");
      slot.className = "attachment-preview-page-slot";
      slot.setAttribute("role", "group");
      slot.setAttribute("aria-label", "Page " + pageNumber + " of " + total);
      const canvas = document.createElement("canvas");
      canvas.className = "attachment-preview-page";
      canvas.setAttribute("aria-hidden", "true");
      const text = document.createElement("div");
      text.className = "sr";
      text.dir = "auto";
      const placeholder = placeholderSize(base);
      canvas.width = placeholder.width;
      canvas.height = placeholder.height;
      slot.append(canvas, text);
      const entry = {
        page,
        pageNumber,
        base,
        rotation,
        slot,
        canvas,
        text,
        error: null,
        retryHadFocus: false,
        renderTask: null,
        token: 0,
        painted: false,
        atWidth: 0,
        dropped: false,
        visible: false,
      };
      bySlot.set(slot, entry);
      if (entries.at(-1)?.pageNumber > pageNumber) {
        const index = entries.findIndex(row => row.pageNumber > pageNumber);
        pages.insertBefore(slot, entries[index].slot);
        entries.splice(index, 0, entry);
      } else {
        entries.push(entry);
        pages.appendChild(slot);
      }
      syncAlignment();
      return entry;
    };

    const readText = (entry) => {
      if (!entry?.page || settled) return Promise.resolve(null);
      entry.textPromise ??= (async () => {
        let text = null;
        let hint = "Text could not be extracted from this page. Save or Open it instead.";
        try {
          const content = await entry.page.getTextContent();
          text = content.items.map((item) => item.str + (item.hasEOL ? "\n" : " ")).join("").trim();
          hint = "No extractable text on this page. Save or Open it instead.";
        } catch { /* A failed extraction is distinct from an empty page. */ }
        if (!settled) entry.text.textContent = text || hint;
        return text;
      })();
      return entry.textPromise;
    };

    const isFocusUnanchored = (active) => (
      !active || active === document.body || active === document.documentElement
    );

    const paint = async (entry) => {
      if (settled || entry.dropped || (signal && signal.aborted)) return;
      const token = ++entry.token;
      let cssWidth = measureContentWidth(false);
      if (cssWidth < 2) {
        await new Promise((resolve) => requestAnimationFrame(resolve));
        cssWidth = measureContentWidth(true);
      }
      if (settled || token !== entry.token || entry.dropped || (signal && signal.aborted)) return;
      if (cssWidth < 2) throw new Error("PDF preview has no space.");
      if (entry.painted && Math.abs(entry.atWidth - cssWidth) < 2) return;
      if (entry.renderTask) {
        const previousTask = entry.renderTask;
        entry.renderTask = null;
        try { previousTask.cancel(); } catch { /* already finished */ }
        try { await previousTask.promise; } catch { /* cancellation */ }
      }
      if (settled || token !== entry.token || entry.dropped || (signal && signal.aborted)) return;
      const size = pdfPreviewBitmap(entry.base.width, entry.base.height, cssWidth, window.devicePixelRatio || 1);
      const viewport = entry.page.getViewport({
        scale: Math.min(size.bitmapWidth / entry.base.width, size.bitmapHeight / entry.base.height),
        rotation: entry.rotation,
      });
      entry.painted = false;
      entry.atWidth = 0;
      entry.canvas.width = Math.max(1, Math.floor(viewport.width));
      entry.canvas.height = Math.max(1, Math.floor(viewport.height));
      const context = entry.canvas.getContext("2d");
      const renderTask = entry.page.render({ canvasContext: context, viewport });
      entry.renderTask = renderTask;
      try {
        await renderTask.promise;
      } catch (error) {
        if (isCancelled(error) || settled || token !== entry.token || (signal && signal.aborted)) return;
        try { renderTask.cancel(); } catch { /* already failed */ }
        throw error;
      } finally {
        if (entry.renderTask === renderTask) entry.renderTask = null;
      }
      if (settled || token !== entry.token || entry.dropped) return;
      entry.painted = true;
      entry.atWidth = cssWidth;
      entry.canvas.hidden = false;
      if (entry.error) {
        const active = document.activeElement;
        if (entry.error.contains(active) || (entry.retryHadFocus && isFocusUnanchored(active))) {
          stage.focus();
        }
        entry.error.remove();
      }
      entry.error = null;
      entry.errorTextNode = null;
      entry.retryButton = null;
      entry.retryHadFocus = false;
      entry.errorCount = 0;
      syncAlignment();
    };

    const setErrorStatus = (entry, text) => {
      if (!entry.error) return;
      if (entry.errorTextNode) {
        entry.errorTextNode.data = text;
      } else {
        entry.error.textContent = text;
        if (entry.retryButton) entry.error.appendChild(entry.retryButton);
      }
    };

    const showSlotError = (entry) => {
      entry.painted = false;
      entry.atWidth = 0;
      entry.canvas.hidden = true;
      if (entry.error) {
        entry.errorCount = (entry.errorCount || 1) + 1;
        if (entry.retryButton) entry.retryButton.disabled = false;
        setErrorStatus(entry, "This page still could not be previewed (attempt " + entry.errorCount + "). ");
        return;
      }
      entry.errorCount = 1;
      const note = document.createElement("p");
      note.className = "attachment-preview-page-error";
      note.setAttribute("role", "status");
      const retry = document.createElement("button");
      retry.type = "button";
      retry.className = "ghost";
      retry.textContent = "Retry";
      retry.setAttribute("aria-label", "Retry page " + entry.pageNumber);
      const textNode = typeof document.createTextNode === "function"
        ? document.createTextNode("This page could not be previewed. ")
        : null;
      if (textNode) {
        note.append(textNode, retry);
      } else {
        note.textContent = "This page could not be previewed. ";
        note.appendChild(retry);
      }
      entry.error = note;
      entry.errorTextNode = textNode;
      entry.retryButton = retry;
      retry.addEventListener("click", () => {
        if (settled || retry.disabled) return;
        const active = document.activeElement;
        entry.retryHadFocus = active === retry || Boolean(entry.error && entry.error.contains(active));
        retry.disabled = true;
        setErrorStatus(entry, "Retrying page " + entry.pageNumber + "… ");
        void queuePaint(entry).finally(() => {
          const restoreFocus = Boolean(entry.retryHadFocus);
          entry.retryHadFocus = false;
          if (!settled && entry.error && entry.retryButton === retry) {
            retry.disabled = false;
            if (restoreFocus && isFocusUnanchored(document.activeElement)) {
              retry.focus();
            }
          }
        });
      });
      entry.slot.appendChild(note);
    };

    const queuePaint = (entry) => enqueue(() => {
      if (settled || entry.dropped || !entry.visible || (signal && signal.aborted)) return;
      return paint(entry).catch((error) => {
        if (settled || (signal && signal.aborted) || isCancelled(error)) return;
        showSlotError(entry);
      });
    });

    const firstPage = await pdf.getPage(1);
    if (settled || (signal && signal.aborted)) return;
    const first = makeEntry(firstPage, 1);
    const requests = new Map([[1, Promise.resolve(first)]]);
    const getEntry = (pageNumber) => {
      if (settled) return Promise.resolve(null);
      if (!requests.has(pageNumber)) requests.set(pageNumber, (async () => {
        let entry;
        try {
          const page = await pdf.getPage(pageNumber);
          if (settled) return null;
          entry = makeEntry(page, pageNumber);
        } catch (error) {
          if (settled || isCancelled(error)) return null;
          entry = makeEntry(null, pageNumber);
          const note = document.createElement("p");
          note.className = "attachment-preview-page-error";
          note.textContent = "This page could not be previewed.";
          entry.canvas.hidden = true;
          entry.slot.appendChild(note);
        }
        if (entry.page) observer?.observe(entry.slot);
        return entry;
      })());
      return requests.get(pageNumber);
    };
    resize = new ResizeObserver((records) => {
      if (settled) return;
      cachedHorizontalPadding = null;
      const observed = extractObservedContentWidth(records, pages, stage);
      cachedContentWidth = observed !== null ? observed : 0;
      if (!readyForResizeRepaint) return;
      if (resizeTimer) clearTimeout(resizeTimer);
      resizeTimer = setTimeout(() => {
        resizeTimer = null;
        if (settled) return;
        const width = cachedContentWidth >= 2 ? cachedContentWidth : measureContentWidth(true);
        if (width < 2 || Math.abs(width - lastResizeWidth) < 2) return;
        lastResizeWidth = width;
        for (const entry of entries) {
          if (!entry.visible) continue;
          queuePaint(entry);
        }
      }, 120);
    });
    resize.observe(pages);
    if (stage !== pages) resize.observe(stage);

    first.visible = true;
    await enqueue(() => paint(first));
    if (settled || (signal && signal.aborted)) return;
    lastResizeWidth = first.atWidth || measureContentWidth(false);
    readyForResizeRepaint = true;
    removeStageBusy();
    if (options.onFirstPage) options.onFirstPage();
    if (settled || (signal && signal.aborted)) return;
    pages.removeAttribute("aria-busy");
    observer = new IntersectionObserver((records) => {
      for (const record of records) {
        const entry = bySlot.get(record.target);
        if (!entry || settled) continue;
        if (record.isIntersecting) {
          entry.visible = true;
          entry.dropped = false;
          queuePaint(entry).then(() => {
            if (!settled && !entry.dropped) void readText(entry);
          });
        } else {
          entry.visible = false;
          entry.dropped = true;
          entry.painted = false;
          entry.token += 1;
          if (entry.renderTask) {
            try { entry.renderTask.cancel(); } catch { /* already finished */ }
            entry.renderTask = null;
          }
          const placeholder = placeholderSize(entry.base);
          entry.canvas.width = placeholder.width;
          entry.canvas.height = placeholder.height;
          try { entry.page.cleanup(); } catch { /* page has nothing cached */ }
          syncAlignment();
        }
      }
    }, { root: stage, rootMargin: "800px 0px" });
    observer.observe(first.slot);

    if (stage.parentElement) {
      const mountedControls = mountPdfPreviewControls({
        stage, total, entries, getEntry, readText, queuePaint, isClosed: () => settled,
        rotate(entry, delta) {
          entry.rotation = (entry.rotation + delta + 360) % 360;
          entry.base = entry.page.getViewport({ scale: 1, rotation: entry.rotation });
          entry.painted = false;
          entry.token += 1;
          entry.renderTask?.cancel();
        },
      });
      disposeControls = mountedControls.dispose;
      syncAlignment = mountedControls.syncAlignment;
    }
    await readText(first);
    if (settled) return;

    // Fake-worker promises can settle in microtasks; yield to input between pages
    // and defer to active visible page paints so large PDFs never lock the main thread.
    // Admit page slots progressively without eagerly extracting text for every page;
    // Find extracts and caches page text on demand.
    void (async () => {
      let lastYield = typeof performance !== "undefined" ? performance.now() : Date.now();
      for (let pageNumber = 2; pageNumber <= total; pageNumber += 1) {
        if (paintInFlight) await paintChain;
        const now = typeof performance !== "undefined" ? performance.now() : Date.now();
        if (pageNumber === 2 || pageNumber % 2 === 0 || now - lastYield >= 8) {
          await yieldToMainThread();
          lastYield = typeof performance !== "undefined" ? performance.now() : Date.now();
        }
        if (settled || (signal && signal.aborted)) return;
        await getEntry(pageNumber);
      }
    })();
  } catch (error) {
    const clearPages = !settled && !(signal && signal.aborted);
    shutdown();
    if (clearPages) {
      pages.replaceChildren();
      pages.classList?.remove("is-revealed");
      pages.hidden = true;
    }
    throw error;
  } finally {
    if (!armed) shutdown();
  }
}

window.morrowPdf = {
  render: renderPdfPages,
  pdfPreviewBitmap,
};
