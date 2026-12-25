(function () {
  "use strict";

  const ZOOM_MIN = 0.01;
  const ZOOM_MAX = 4;
  const ZOOM_STEP = 1.25;
  const VIEW_PADDING = 12;
  const messageKey = email => JSON.stringify([email?.accountId, email?.id, email?.folderId, email?.bodyEpoch]);

  function create(dialog, kindOf, selectFile) {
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
      selectFile(owner(), file, owner);
    }

    function endDrag() {
      if (!drag) return;
      suppressDblClick = drag.moved;
      if (image.hasPointerCapture(drag.id)) image.releasePointerCapture(drag.id);
      drag = undefined;
      stage.classList.remove("is-dragging-image");
    }

    function resetImage() {
      cancelResizeFrame();
      resize.disconnect();
      endDrag();
      suppressDblClick = false;
      mode = "fit";
      scale = 1;
      stage.scrollLeft = stage.scrollTop = 0;
      image.style.removeProperty("width");
      image.style.removeProperty("height");
      stage.classList.remove("can-pan-image");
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
          ? "Image preview. Left and right arrow keys switch images when fit; arrow keys pan when zoomed. Double-click toggles actual size and fit. Plus or minus zoom, 1 shows actual size, and 0 fits."
          : "Image preview. Arrow keys pan when zoomed. Double-click toggles actual size and fit. Plus or minus zoom, 1 shows actual size, and 0 fits.",
      );
      count.textContent = `Image ${index + 1} of ${files.length} · ${file.filename || "Attachment"}`;
      previous.setAttribute("aria-disabled", String(index === 0));
      next.setAttribute("aria-disabled", String(index === files.length - 1));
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
      zoomButtons.forEach(button => button.setAttribute("aria-disabled", "false"));
      sizeImage(currentToken);
      resize.observe(stage);
      return true;
    }

    async function decode(token) {
      if (!isTokenCurrent(token)) return false;
      const currentToken = previewToken;
      if (typeof image.decode === "function") {
        try {
          await image.decode();
        } catch (err) {
          if (!isTokenCurrent(currentToken)) return false;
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
    stage.addEventListener("pointerdown", event => {
      suppressDblClick = false;
      if (event.target !== image || event.button !== 0 || event.pointerType === "touch" ||
          !stage.classList.contains("can-pan-image")) return;
      stage.focus({ preventScroll: true });
      image.setPointerCapture(event.pointerId);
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

    return { show, clear, ready, decode, isCurrent, matches, active: () => index >= 0, token: () => previewToken };
  }

  window.morrowImagePreview = { create };
})();
