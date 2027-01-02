(function () {
  "use strict";

  const SVG_NS = "http://www.w3.org/2000/svg";
  const ZOOM_MIN = 0.01;
  const ZOOM_MAX = 4;
  const ZOOM_STEP = 1.25;
  const VIEW_PADDING = 12;
  const messageKey = email => JSON.stringify([email?.accountId, email?.id, email?.folderId, email?.bodyEpoch]);

  function setAttr(el, name, value) {
    if (el && typeof el.setAttribute === "function") {
      el.setAttribute(name, value);
    }
  }

  function createIcon(doc, className, parts) {
    if (!doc || typeof doc.createElementNS !== "function") return null;
    const svg = doc.createElementNS(SVG_NS, "svg");
    setAttr(svg, "class", `ico ${className}`);
    setAttr(svg, "viewBox", "0 0 24 24");
    setAttr(svg, "width", "15");
    setAttr(svg, "height", "15");
    setAttr(svg, "fill", "none");
    setAttr(svg, "stroke", "currentColor");
    setAttr(svg, "stroke-width", "2");
    setAttr(svg, "stroke-linecap", "round");
    setAttr(svg, "stroke-linejoin", "round");
    setAttr(svg, "aria-hidden", "true");
    for (const [tag, attrs] of parts) {
      const node = doc.createElementNS(SVG_NS, tag);
      for (const [key, val] of Object.entries(attrs)) {
        setAttr(node, key, String(val));
      }
      svg.append(node);
    }
    return svg;
  }

  function decorateControl(doc, button, className, parts, labelText, iconAfter = false) {
    if (!doc || !button || typeof button.replaceChildren !== "function") return;
    if (typeof button.querySelector === "function" && button.querySelector("svg.ico")) return;
    const svg = createIcon(doc, className, parts);
    if (!svg) return;
    if (labelText) {
      const span = doc.createElement("span");
      span.textContent = labelText;
      if (iconAfter) button.replaceChildren(span, svg);
      else button.replaceChildren(svg, span);
      button.classList?.add("image-preview-btn-label");
    } else {
      button.replaceChildren(svg);
      button.classList?.add("image-preview-btn-icon");
    }
  }

  function create(dialog, kindOf, selectFile) {
    const doc = dialog?.ownerDocument || (typeof document !== "undefined" ? document : null);
    const find = selector => dialog.querySelector(selector);
    const controls = find(".image-preview-controls");
    const stage = find("#attachment-preview-stage");
    const image = find("#attachment-preview-image");
    const previous = find("[data-image-previous]");
    const next = find("[data-image-next]");
    const count = find("[data-image-count]");
    const zoom = find("[data-image-zoom]");
    const zoomIn = find("[data-image-zoom-in]");
    const zoomOut = find("[data-image-zoom-out]");
    const actual = find("[data-image-actual]");
    const fit = find("[data-image-fit]");
    const zoomButtons = [zoomIn, zoomOut, actual, fit];
    let files = [];
    let index = -1;
    let pendingIndex = -1;
    let key = "";
    let signature = "";
    let owner;
    let checkedEmail;
    let mode = "fit";
    let scale = 1;
    let drag;
    let suppressDblClick = false;
    let previewToken = 0;
    let activeToken = 0;
    let resizeFrame = 0;
    let loaderEl = null;
    let boundToStageBusy = false;
    let stageBusyObserver = null;

    decorateControl(doc, previous, "ico-chev-l", [
      ["polyline", { class: "ico-p ico-head", points: "15 18 9 12 15 6" }],
    ], "Previous", false);
    decorateControl(doc, next, "ico-chev-r", [
      ["polyline", { class: "ico-p ico-head", points: "9 18 15 12 9 6" }],
    ], "Next", true);
    decorateControl(doc, zoomOut, "ico-search", [
      ["circle", { class: "ico-p ico-lens", cx: 11, cy: 11, r: 7 }],
      ["line", { class: "ico-p ico-lens", x1: 21, y1: 21, x2: 16.65, y2: 16.65 }],
      ["line", { class: "ico-p ico-lens", x1: 8, y1: 11, x2: 14, y2: 11 }],
    ], "");
    decorateControl(doc, zoomIn, "ico-search", [
      ["circle", { class: "ico-p ico-lens", cx: 11, cy: 11, r: 7 }],
      ["line", { class: "ico-p ico-lens", x1: 21, y1: 21, x2: 16.65, y2: 16.65 }],
      ["line", { class: "ico-p ico-lens", x1: 11, y1: 8, x2: 11, y2: 14 }],
      ["line", { class: "ico-p ico-lens", x1: 8, y1: 11, x2: 14, y2: 11 }],
    ], "");
    decorateControl(doc, actual, "ico-image-actual", [
      ["polyline", { class: "ico-p ico-corner-tl", points: "9 4 4 4 4 9" }],
      ["polyline", { class: "ico-p ico-corner-tr", points: "15 4 20 4 20 9" }],
      ["polyline", { class: "ico-p ico-corner-bl", points: "4 15 4 20 9 20" }],
      ["polyline", { class: "ico-p ico-corner-br", points: "20 15 20 20 15 20" }],
    ], "Actual size", false);
    decorateControl(doc, fit, "ico-image-fit", [
      ["polyline", { class: "ico-p ico-corner-tl", points: "4 9 9 9 9 4" }],
      ["polyline", { class: "ico-p ico-corner-tr", points: "20 9 15 9 15 4" }],
      ["polyline", { class: "ico-p ico-corner-bl", points: "9 20 9 15 4 15" }],
      ["polyline", { class: "ico-p ico-corner-br", points: "15 20 15 15 20 15" }],
    ], "Fit", false);

    function disconnectStageBusyObserver() {
      if (stageBusyObserver) {
        stageBusyObserver.disconnect();
        stageBusyObserver = null;
      }
      boundToStageBusy = false;
    }

    function setLoading(on, labelText = "Loading image…") {
      stage.classList?.toggle("is-image-loading", Boolean(on));
      if (!on) {
        if (loaderEl && typeof loaderEl.remove === "function") loaderEl.remove();
        loaderEl = null;
        return;
      }
      if (!doc || typeof doc.createElement !== "function" || typeof stage.appendChild !== "function") return;
      if (!loaderEl) {
        loaderEl = doc.createElement("div");
        loaderEl.className = "image-preview-loader";
        setAttr(loaderEl, "data-image-loader", "1");
        const spinner = doc.createElement("div");
        spinner.className = "image-preview-spinner";
        setAttr(spinner, "aria-hidden", "true");
        const label = doc.createElement("p");
        label.className = "image-preview-loader-label";
        loaderEl.append(spinner, label);
        stage.appendChild(loaderEl);
      }
      const hostBusy = typeof stage.getAttribute === "function" && stage.getAttribute("aria-busy") === "true";
      if (hostBusy) {
        setAttr(loaderEl, "aria-hidden", "true");
        if (typeof loaderEl.removeAttribute === "function") {
          loaderEl.removeAttribute("role");
          loaderEl.removeAttribute("aria-live");
        }
      } else {
        if (typeof loaderEl.removeAttribute === "function") loaderEl.removeAttribute("aria-hidden");
        setAttr(loaderEl, "role", "status");
        setAttr(loaderEl, "aria-live", "polite");
      }
      const label = typeof loaderEl.querySelector === "function"
        ? loaderEl.querySelector(".image-preview-loader-label")
        : null;
      if (label) {
        label.textContent = typeof labelText === "string" && labelText.trim()
          ? labelText.trim()
          : "Loading image…";
      }
    }

    function observeStageBusy() {
      disconnectStageBusyObserver();
      if (typeof stage.getAttribute !== "function" || stage.getAttribute("aria-busy") !== "true") return;
      boundToStageBusy = true;
      if (typeof MutationObserver !== "function") return;
      stageBusyObserver = new MutationObserver(() => {
        if (boundToStageBusy && stage.getAttribute("aria-busy") !== "true") {
          disconnectStageBusyObserver();
          setLoading(false);
        }
      });
      stageBusyObserver.observe(stage, { attributes: true, attributeFilter: ["aria-busy"] });
    }
    function cancelResizeFrame() {
      if (resizeFrame && typeof cancelAnimationFrame === "function") {
        cancelAnimationFrame(resizeFrame);
      }
      resizeFrame = 0;
    }
    function scheduleSizeImage() {
      if (typeof requestAnimationFrame !== "function") {
        sizeImage();
        return;
      }
      if (resizeFrame) return;
      const token = previewToken;
      resizeFrame = requestAnimationFrame(() => {
        resizeFrame = 0;
        sizeImage(token);
      });
    }
    const resize = new ResizeObserver(() => scheduleSizeImage());

    function imagesOf(email) {
      return (email?.attachments || []).filter(file => file?.id && kindOf(file) === "image");
    }

    function fileSignature(list) {
      return JSON.stringify(list.map(file => [file.id, file.filename, file.size, file.mimeType, file.contentType, file.storageUrl]));
    }

    function matches(email) {
      return !!email && messageKey(email) === key && fileSignature(imagesOf(email)) === signature;
    }

    function isOwnerCurrent(recheckFiles = false) {
      if (index < 0 || !dialog.open) return false;
      const email = owner();
      if (!recheckFiles && email && email === checkedEmail) return true;
      if (!matches(email)) return false;
      checkedEmail = email;
      return true;
    }

    function isTokenCurrent(token) {
      if (index < 0 || activeToken !== previewToken) return false;
      return token === undefined || token === previewToken;
    }

    function isCurrent(recheckFiles = false, token) {
      if (!isOwnerCurrent(recheckFiles)) return false;
      if (token !== undefined) return isTokenCurrent(token);
      if (recheckFiles) return true;
      return isTokenCurrent();
    }

    function navigate(offset) {
      if (!isOwnerCurrent(false)) return;
      const baseIndex = pendingIndex >= 0 ? pendingIndex : index;
      const targetIndex = baseIndex + offset;
      const file = files[targetIndex];
      if (!file) return;
      pendingIndex = targetIndex;
      ++previewToken;
      activeToken = 0;
      resetImage();
      setLoading(true, "Loading image…");
      selectFile(owner(), file, owner);
    }

    function endDrag() {
      if (!drag) return;
      suppressDblClick = drag.moved;
      if (typeof image.hasPointerCapture === "function" && image.hasPointerCapture(drag.id)) {
        try { image.releasePointerCapture(drag.id); } catch {}
      }
      drag = undefined;
      stage.classList.remove("is-dragging-image");
    }

    function resetImage() {
      cancelResizeFrame();
      resize.disconnect();
      disconnectStageBusyObserver();
      endDrag();
      suppressDblClick = false;
      mode = "fit";
      scale = 1;
      stage.scrollLeft = stage.scrollTop = 0;
      image.style.removeProperty("width");
      image.style.removeProperty("height");
      stage.classList.remove("can-pan-image");
      setLoading(false);
      zoom.textContent = "";
      zoomButtons.forEach(button => button.setAttribute("aria-disabled", "true"));
      actual.setAttribute("aria-pressed", "false");
      fit.setAttribute("aria-pressed", "false");
    }

    function clear() {
      ++previewToken;
      activeToken = 0;
      resetImage();
      index = -1;
      pendingIndex = -1;
      files = [];
      key = signature = "";
      owner = checkedEmail = undefined;
      controls.hidden = true;
      count.textContent = "";
      count.hidden = true;
      stage.setAttribute("aria-label", "Attachment preview");
    }

    function show(email, file, getOwner) {
      resetImage();
      pendingIndex = -1;
      const token = ++previewToken;
      activeToken = token;
      key = messageKey(email);
      files = imagesOf(email);
      index = files.findIndex(candidate => candidate.id === file.id);
      if (index === -1) index = files.push(file) - 1;
      signature = fileSignature(files);
      owner = getOwner;
      checkedEmail = email;
      controls.hidden = false;
      stage.setAttribute(
        "aria-label",
        files.length > 1
          ? "Image preview. Arrow keys browse when fit or pan when zoomed; double-click toggles size; +/- zoom, 1 actual, 0 fit."
          : "Image preview. Arrow keys pan when zoomed; double-click toggles size; +/- zoom, 1 actual, 0 fit.",
      );
      if (files.length > 1) {
        count.textContent = `Image ${index + 1} of ${files.length} · ${file.filename || "Attachment"}`;
        count.hidden = false;
      } else {
        count.textContent = "";
        count.hidden = true;
      }
      previous.setAttribute("aria-disabled", String(index === 0));
      next.setAttribute("aria-disabled", String(index === files.length - 1));
      setLoading(true, "Loading image…");
      observeStageBusy();
      return token;
    }

    function fitScale(pixelRatio) {
      return Math.min(1, Math.max(1, stage.clientWidth - 2 * VIEW_PADDING) * pixelRatio / image.naturalWidth,
        Math.max(1, stage.clientHeight - 2 * VIEW_PADDING) * pixelRatio / image.naturalHeight);
    }

    function sizeImage(token) {
      if (!isTokenCurrent(token)) return;
      if (image.hidden || !image.naturalWidth) return;
      const pixelRatio = window.devicePixelRatio || 1;
      if (mode === "fit") scale = fitScale(pixelRatio);
      image.style.width = `${image.naturalWidth * scale / pixelRatio}px`;
      image.style.height = `${image.naturalHeight * scale / pixelRatio}px`;
      stage.classList.toggle("can-pan-image", stage.scrollWidth > stage.clientWidth || stage.scrollHeight > stage.clientHeight);
      const percent = `${Math.max(1, Math.round(scale * 100))}%`;
      const label = mode === "fit" ? `Fit · ${percent}` : percent;
      if (zoom.textContent !== label) zoom.textContent = label;
      zoomOut.setAttribute("aria-disabled", String(scale <= ZOOM_MIN));
      zoomIn.setAttribute("aria-disabled", String(scale >= ZOOM_MAX));
      actual.setAttribute("aria-pressed", String(mode !== "fit" && scale === 1));
      fit.setAttribute("aria-pressed", String(mode === "fit"));
    }

    function ready(token) {
      if (!isTokenCurrent(token)) return false;
      const currentToken = previewToken;
      disconnectStageBusyObserver();
      setLoading(false);
      zoomButtons.forEach(button => button.setAttribute("aria-disabled", "false"));
      sizeImage(currentToken);
      resize.observe(stage);
      return true;
    }

    async function decode(token) {
      if (!isTokenCurrent(token)) return false;
      const currentToken = previewToken;
      setLoading(true, "Decoding image…");
      if (typeof image.decode === "function") {
        try {
          await image.decode();
        } catch (err) {
          if (!isTokenCurrent(currentToken)) return false;
          disconnectStageBusyObserver();
          setLoading(false);
          throw err;
        }
      }
      if (!isTokenCurrent(currentToken)) return false;
      return ready(currentToken);
    }

    function setZoom(value) {
      if (!isTokenCurrent() || image.hidden || !image.naturalWidth) return;
      if (value !== "fit") {
        if ((value <= scale && scale <= ZOOM_MIN) || (value >= scale && scale >= ZOOM_MAX)) return;
        const nextScale = Math.min(ZOOM_MAX, Math.max(Math.min(ZOOM_MIN, scale), value));
        if (mode === "manual" && nextScale === scale) return;
      }
      const before = image.getBoundingClientRect();
      const view = stage.getBoundingClientRect();
      const x = view.left + stage.clientWidth / 2;
      const y = view.top + stage.clientHeight / 2;
      mode = value === "fit" ? "fit" : "manual";
      if (mode === "manual") scale = Math.min(ZOOM_MAX, Math.max(Math.min(ZOOM_MIN, scale), value));
      sizeImage();
      if (mode === "fit") {
        stage.scrollLeft = stage.scrollTop = 0;
        return;
      }
      const after = image.getBoundingClientRect();
      if (before.width > 0 && before.height > 0) {
        stage.scrollLeft += after.left + after.width * (x - before.left) / before.width - x;
        stage.scrollTop += after.top + after.height * (y - before.top) / before.height - y;
      }
    }

    previous.addEventListener("click", () => navigate(-1));
    next.addEventListener("click", () => navigate(1));
    zoomOut.addEventListener("click", () => { if (scale <= ZOOM_MIN) return; setZoom(scale / ZOOM_STEP); });
    zoomIn.addEventListener("click", () => { if (scale >= ZOOM_MAX) return; setZoom(scale * ZOOM_STEP); });
    actual.addEventListener("click", () => setZoom(1));
    fit.addEventListener("click", () => setZoom("fit"));
    image.addEventListener("dblclick", () => {
      if (suppressDblClick) {
        suppressDblClick = false;
        return;
      }
      if (index < 0 || image.hidden || !image.naturalWidth) return;
      setZoom(mode === "fit" ? 1 : "fit");
    });

    function isTextEntry(target) {
      if (!target) return false;
      if (target.isContentEditable) return true;
      const control = typeof target.closest === "function" ? target.closest("input, textarea, select") : target;
      if (!control) return false;
      const tag = String(control.tagName || "").toUpperCase();
      if (tag === "TEXTAREA" || tag === "SELECT") return true;
      if (tag === "INPUT") {
        return !["button", "checkbox", "radio", "range", "file", "submit", "reset", "color"].includes(
          String(control.type || "text").toLowerCase(),
        );
      }
      return false;
    }

    const zoomKeys = {
      "+": () => setZoom(scale * ZOOM_STEP),
      "=": () => setZoom(scale * ZOOM_STEP),
      "-": () => setZoom(scale / ZOOM_STEP),
      "0": () => setZoom("fit"),
      "1": () => setZoom(1),
    };
    const stageKeys = {
      ArrowLeft: () => { stage.scrollLeft -= 48; },
      ArrowRight: () => { stage.scrollLeft += 48; },
      ArrowUp: () => { stage.scrollTop -= 48; },
      ArrowDown: () => { stage.scrollTop += 48; },
    };
    dialog.addEventListener("keydown", event => {
      if (index < 0 || event.altKey || event.ctrlKey || event.metaKey || event.defaultPrevented) return;
      const canFitBrowse = mode === "fit" && files.length > 1 && !stage.classList.contains("can-pan-image");
      if (event.key === "PageUp") navigate(-1);
      else if (event.key === "PageDown") navigate(1);
      else if (!isTextEntry(event.target) && canFitBrowse && event.key === "ArrowLeft") navigate(-1);
      else if (!isTextEntry(event.target) && canFitBrowse && event.key === "ArrowRight") navigate(1);
      else if (!isTextEntry(event.target) && Object.hasOwn(zoomKeys, event.key)) zoomKeys[event.key]();
      else if (event.target === stage && Object.hasOwn(stageKeys, event.key)) stageKeys[event.key]();
      else return;
      event.preventDefault();
      event.stopPropagation();
    });
    image.addEventListener("error", () => {
      if (index < 0) return;
      disconnectStageBusyObserver();
      setLoading(false);
    });
    stage.addEventListener("pointerdown", event => {
      suppressDblClick = false;
      if (event.target !== image || event.button !== 0 || event.pointerType === "touch" ||
          !stage.classList.contains("can-pan-image")) return;
      stage.focus({ preventScroll: true });
      if (typeof image.setPointerCapture === "function") {
        try { image.setPointerCapture(event.pointerId); } catch {}
      }
      stage.classList.add("is-dragging-image");
      drag = { id: event.pointerId, x: event.clientX, y: event.clientY, left: stage.scrollLeft, top: stage.scrollTop, moved: false };
    });
    stage.addEventListener("pointermove", event => {
      if (event.pointerId !== drag?.id) return;
      if (Math.abs(event.clientX - drag.x) > 3 || Math.abs(event.clientY - drag.y) > 3) drag.moved = true;
      stage.scrollLeft = drag.left + drag.x - event.clientX;
      stage.scrollTop = drag.top + drag.y - event.clientY;
    });
    for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) {
      stage.addEventListener(type, event => { if (event.pointerId === drag?.id) endDrag(); });
    }

    return { show, clear, ready, decode, setLoading, isCurrent, matches, active: () => index >= 0, token: () => previewToken };
  }

  window.morrowImagePreview = { create };
})();
