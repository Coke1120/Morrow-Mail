(function initMorrowCursorCompanion(global) {
  "use strict";

  const STORAGE_KEY = "morrow.cursorCompanion.v1";
  const CUSTOM_STORAGE_KEY = "morrow.cursorCompanion.custom.v1";
  const BUILTIN_PETS = Object.freeze(["morrow", "dog", "cat", "lion", "tiger", "elephant", "panda"]);
  const VALID_PREFS = new Set(["morrow", "dog", "cat", "lion", "tiger", "elephant", "panda", "custom", "off"]);
  const DEFAULT_PREF = "morrow";
  const MAX_CUSTOM_GIF_BYTES = 512 * 1024;
  const CANVAS_SIZE = 88;
  const SPRITE_SIZE = 44;
  const EDGE_PAD = 8;
  const STOP_RADIUS = 28;
  const WAKE_RADIUS = 36;
  const FLIP_DEADZONE = 6;
  const MIN_VIEWPORT_W = 320;
  const MIN_VIEWPORT_H = 240;
  const SUGGESTED_PROMPT =
    "Cute chibi character side-profile walking to the right (+X), 6-8 frame seamless walk cycle, " +
    "transparent or solid neutral background, clean silhouette readable on light and dark themes, " +
    "lightweight 88x88 animated GIF.";

  const doc = global && global.document ? global.document : null;
  const win = global && typeof global.addEventListener === "function" ? global : null;

  function isExcludedRole() {
    try {
      if (!win || !win.location || typeof win.location.search !== "string") return false;
      const role = new URLSearchParams(win.location.search).get("role");
      return role === "translate";
    } catch {
      return false;
    }
  }

  function isNonVisualTestEnv() {
    try {
      const ua = win && win.navigator && typeof win.navigator.userAgent === "string" ? win.navigator.userAgent : "";
      if (/jsdom/i.test(ua)) return true;
      if (!win || typeof win.requestAnimationFrame !== "function") return true;
      return false;
    } catch {
      return true;
    }
  }

  function isPureAppleWebKit() {
    try {
      const ua = win && win.navigator && typeof win.navigator.userAgent === "string" ? win.navigator.userAgent : "";
      return /AppleWebKit/.test(ua) && !/Chrome|Chromium|Edg|jsdom/i.test(ua);
    } catch {
      return false;
    }
  }

  function shouldUsePopover(el = container) {
    return !isPureAppleWebKit() && !!(el && typeof el.showPopover === "function");
  }

  function safeStorageGet(key) {
    try {
      if (!win || !win.localStorage) return null;
      return win.localStorage.getItem(key);
    } catch {
      return null;
    }
  }

  function safeStorageSet(key, value) {
    try {
      if (!win || !win.localStorage) return false;
      win.localStorage.setItem(key, value);
      return true;
    } catch {
      return false;
    }
  }

  function safeStorageRemove(key) {
    try {
      if (!win || !win.localStorage) return false;
      win.localStorage.removeItem(key);
      return true;
    } catch {
      return false;
    }
  }

  function readCustomGif() {
    const raw = safeStorageGet(CUSTOM_STORAGE_KEY);
    if (!raw) return null;
    try {
      const parsed = JSON.parse(raw);
      if (!parsed || typeof parsed !== "object") return null;
      if (typeof parsed.walkDataUrl !== "string" || !parsed.walkDataUrl.startsWith("data:image/gif;base64,")) return null;
      if (typeof parsed.restDataUrl !== "string" || !parsed.restDataUrl.startsWith("data:image/png;base64,")) return null;
      return {
        walkDataUrl: parsed.walkDataUrl,
        restDataUrl: parsed.restDataUrl,
        name: typeof parsed.name === "string" && parsed.name.trim() ? parsed.name.trim().slice(0, 80) : "custom.gif",
      };
    } catch {
      return null;
    }
  }

  function normalizePref(value) {
    const clean = typeof value === "string" ? value.trim().toLowerCase() : "";
    if (!VALID_PREFS.has(clean)) return DEFAULT_PREF;
    if (clean === "custom" && !readCustomGif()) return DEFAULT_PREF;
    return clean;
  }

  function getPreference() {
    return normalizePref(safeStorageGet(STORAGE_KEY));
  }

  function bytesToBase64(bytes) {
    let binary = "";
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
    }
    return win.btoa(binary);
  }

  function hasGifMagic(bytes) {
    if (!bytes || bytes.length < 6) return false;
    const header = String.fromCharCode(bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]);
    return header === "GIF87a" || header === "GIF89a";
  }

  function extractStaticFirstFrame(walkDataUrl) {
    return new Promise((resolve, reject) => {
      if (!doc || typeof global.Image !== "function") {
        reject(new Error("Image decoding is unavailable in this environment."));
        return;
      }
      const img = new global.Image();
      img.onload = () => {
        try {
          const nw = img.naturalWidth || img.width || CANVAS_SIZE;
          const nh = img.naturalHeight || img.height || CANVAS_SIZE;
          if (!nw || !nh) {
            reject(new Error("Could not read GIF dimensions."));
            return;
          }
          const scale = Math.min(CANVAS_SIZE / nw, CANVAS_SIZE / nh, 1);
          const drawW = Math.max(1, Math.round(nw * scale));
          const drawH = Math.max(1, Math.round(nh * scale));
          const canvas = doc.createElement("canvas");
          canvas.width = drawW;
          canvas.height = drawH;
          const ctx = canvas.getContext("2d");
          if (!ctx) {
            reject(new Error("Canvas 2D context is unavailable."));
            return;
          }
          ctx.clearRect(0, 0, drawW, drawH);
          ctx.drawImage(img, 0, 0, drawW, drawH);
          const pngUrl = canvas.toDataURL("image/png");
          if (!pngUrl || !pngUrl.startsWith("data:image/png;base64,")) {
            reject(new Error("Failed to extract static rest frame from GIF."));
            return;
          }
          resolve(pngUrl);
        } catch (err) {
          reject(err instanceof Error ? err : new Error("Failed to process GIF frame."));
        }
      };
      img.onerror = () => reject(new Error("Could not decode the selected GIF image."));
      img.src = walkDataUrl;
    });
  }

  function resolveAssets(pref) {
    if (pref === "off") return null;
    if (pref === "custom") {
      const custom = readCustomGif();
      if (custom) return { walk: custom.walkDataUrl, rest: custom.restDataUrl };
      return {
        walk: "./assets/cursor-pets/morrow-walk.gif",
        rest: "./assets/cursor-pets/morrow-rest.png",
      };
    }
    if (BUILTIN_PETS.includes(pref)) {
      return {
        walk: "./assets/cursor-pets/" + pref + "-walk.gif",
        rest: "./assets/cursor-pets/" + pref + "-rest.png",
      };
    }
    return {
      walk: "./assets/cursor-pets/morrow-walk.gif",
      rest: "./assets/cursor-pets/morrow-rest.png",
    };
  }

  const changeListeners = new Set();
  function emitChange() {
    const pref = getPreference();
    const custom = readCustomGif();
    for (const fn of changeListeners) {
      try { fn({ pref, custom }); } catch {}
    }
  }

  // Runtime engine state
  let currentPref = DEFAULT_PREF;
  let active = false;
  let state = "off"; // "off" | "resting" | "walking" | "dormant"
  let container = null;
  let imgEl = null;
  let walkSrc = "";
  let restSrc = "";
  let isWalkSrc = false;
  let listenersBound = false;
  let rafId = 0;
  let frameCount = 0;
  let lastTs = 0;
  let vw = 0;
  let vh = 0;
  let x = 0;
  let y = 0;
  let pointerX = 0;
  let pointerY = 0;
  let hasPointer = false;
  let facingLeft = false;
  let isDragging = false;
  let dragDepth = 0;
  let reducedMotion = false;
  let mediaQuery = null;
  let attrObserver = null;

  function clamp(val, min, max) {
    if (max < min) return min;
    return val < min ? min : val > max ? max : val;
  }

  function readReducedMotion() {
    let mediaReduced = false;
    try {
      mediaReduced = !!(mediaQuery && mediaQuery.matches);
    } catch {
      mediaReduced = false;
    }
    const attrReduced = !!(doc && doc.documentElement && doc.documentElement.getAttribute("data-reduced-motion") === "1");
    return mediaReduced || attrReduced;
  }

  function readViewport() {
    vw = win && typeof win.innerWidth === "number" ? win.innerWidth : 0;
    vh = win && typeof win.innerHeight === "number" ? win.innerHeight : 0;
    return vw >= MIN_VIEWPORT_W && vh >= MIN_VIEWPORT_H;
  }

  function cancelFrame() {
    if (rafId && win && typeof win.cancelAnimationFrame === "function") {
      win.cancelAnimationFrame(rafId);
    }
    rafId = 0;
  }

  function setSpriteImage(walking) {
    if (!imgEl) return;
    const nextSrc = walking ? walkSrc : restSrc;
    if (nextSrc && imgEl.getAttribute("src") !== nextSrc) {
      imgEl.setAttribute("src", nextSrc);
    }
    isWalkSrc = !!walking;
    if (container) {
      container.classList.toggle("is-walking", !!walking);
    }
  }

  function applyTransform() {
    if (!container || reducedMotion) return;
    container.style.transform = "translate3d(" + x.toFixed(1) + "px, " + y.toFixed(1) + "px, 0)";
  }

  function computeGoal(px, py) {
    const maxX = Math.max(EDGE_PAD, vw - SPRITE_SIZE - EDGE_PAD);
    const maxY = Math.max(EDGE_PAD, vh - SPRITE_SIZE - EDGE_PAD);
    const primaryOffsetX = facingLeft ? 20 : -64;
    let gx = clamp(px + primaryOffsetX, EDGE_PAD, maxX);
    let gy = clamp(py - 10, EDGE_PAD, maxY);

    // Corner anti-occlusion: if clamped center sits too close to cursor tip (<24px), flip to opposite side.
    const cx = gx + SPRITE_SIZE / 2;
    const cy = gy + SPRITE_SIZE / 2;
    if (Math.hypot(cx - px, cy - py) < 24) {
      const altOffsetX = facingLeft ? -64 : 20;
      const altX = clamp(px + altOffsetX, EDGE_PAD, maxX);
      const altCx = altX + SPRITE_SIZE / 2;
      if (Math.hypot(altCx - px, cy - py) > Math.hypot(cx - px, cy - py)) {
        gx = altX;
      } else {
        const altY = clamp(py + 28, EDGE_PAD, maxY);
        const altCy = altY + SPRITE_SIZE / 2;
        if (Math.hypot(cx - px, altCy - py) > Math.hypot(cx - px, cy - py)) {
          gy = altY;
        }
      }
    }
    return { gx, gy };
  }

  function promoteTopLayer(options) {
    if (!active || !container || container.hidden) return;
    if (!shouldUsePopover(container)) return;
    const forceReopen = !options || options.force !== false;
    try {
      const isOpen = typeof container.matches === "function" && container.matches(":popover-open");
      if (isOpen) {
        if (!forceReopen) return;
        if (typeof container.hidePopover === "function") container.hidePopover();
      }
      container.showPopover();
    } catch {
      // Fall back silently to fixed z-index: 10090.
    }
  }

  function ensureDom() {
    if (!doc || !doc.body) return false;
    if (!container || !container.isConnected) {
      let existing = doc.getElementById("cursor-companion");
      if (existing) {
        container = existing;
        imgEl = existing.querySelector(".cursor-companion-img");
      } else {
        container = doc.createElement("div");
        container.id = "cursor-companion";
        container.setAttribute("aria-hidden", "true");
        if (shouldUsePopover(container)) {
          container.setAttribute("popover", "manual");
        }
        imgEl = doc.createElement("img");
        imgEl.className = "cursor-companion-img";
        imgEl.setAttribute("alt", "");
        imgEl.setAttribute("aria-hidden", "true");
        imgEl.setAttribute("width", String(SPRITE_SIZE));
        imgEl.setAttribute("height", String(SPRITE_SIZE));
        imgEl.draggable = false;
        container.appendChild(imgEl);
        doc.body.appendChild(container);
      }
    }
    return !!(container && imgEl);
  }

  function destroyDom() {
    if (container) {
      try {
        if (typeof container.hidePopover === "function" && typeof container.matches === "function" && container.matches(":popover-open")) {
          container.hidePopover();
        }
      } catch {}
      if (imgEl) imgEl.removeAttribute("src");
      if (container.parentNode) container.parentNode.removeChild(container);
    }
    container = null;
    imgEl = null;
    isWalkSrc = false;
  }

  function stopToRest() {
    cancelFrame();
    if (!active) return;
    state = doc && doc.hidden ? "dormant" : "resting";
    setSpriteImage(false);
  }

  function updateFacingFromPointer() {
    const pointerDx = pointerX - (x + SPRITE_SIZE / 2);
    if (Math.abs(pointerDx) > FLIP_DEADZONE) {
      facingLeft = pointerDx < 0;
      if (imgEl) imgEl.classList.toggle("is-flipped", facingLeft);
    }
  }

  function resetDragState() {
    dragDepth = 0;
    isDragging = false;
  }

  function step(now) {
    rafId = 0;
    frameCount += 1;
    if (!active || reducedMotion || isDragging || (doc && doc.hidden) || !readViewport()) {
      stopToRest();
      return;
    }
    if (!hasPointer) {
      stopToRest();
      return;
    }

    updateFacingFromPointer();
    const { gx, gy } = computeGoal(pointerX, pointerY);
    const dx = gx - x;
    const dy = gy - y;
    const dist = Math.hypot(dx, dy);

    if (dist <= STOP_RADIUS) {
      stopToRest();
      return;
    }

    const dt = Math.min(Math.max(now - lastTs, 0), 48) / 16.667;
    lastTs = now;
    const stepPx = Math.min(Math.max(dist * 0.14, 1.8), 11.5) * (dt || 1);
    const move = Math.min(stepPx, dist);
    const maxX = Math.max(EDGE_PAD, vw - SPRITE_SIZE - EDGE_PAD);
    const maxY = Math.max(EDGE_PAD, vh - SPRITE_SIZE - EDGE_PAD);
    x = clamp(x + (dx / dist) * move, EDGE_PAD, maxX);
    y = clamp(y + (dy / dist) * move, EDGE_PAD, maxY);
    applyTransform();

    rafId = win.requestAnimationFrame(step);
  }

  function onPointerMove(e) {
    pointerX = e.clientX;
    pointerY = e.clientY;
    hasPointer = true;
    resetDragState();
    if (!active || reducedMotion || state === "dormant") return;
    if (vw < MIN_VIEWPORT_W || vh < MIN_VIEWPORT_H) return;
    if (rafId !== 0) return;

    updateFacingFromPointer();
    const { gx, gy } = computeGoal(pointerX, pointerY);
    const dx = gx - x;
    const dy = gy - y;
    const dist = Math.hypot(dx, dy);
    if (dist > WAKE_RADIUS) {
      state = "walking";
      setSpriteImage(true);
      lastTs = win.performance && typeof win.performance.now === "function" ? win.performance.now() : Date.now();
      rafId = win.requestAnimationFrame(step);
    }
  }

  function onLeave() {
    stopToRest();
  }

  function onBlur() {
    resetDragState();
    stopToRest();
  }

  function onMouseOut(e) {
    if (!e || !e.relatedTarget) {
      stopToRest();
    }
  }

  function onVisibilityChange() {
    if (!active || !container) return;
    if (doc && doc.hidden) {
      cancelFrame();
      state = "dormant";
      setSpriteImage(false);
      container.hidden = true;
    } else {
      state = "resting";
      const okViewport = readViewport();
      container.hidden = !okViewport;
      setSpriteImage(false);
      if (okViewport) promoteTopLayer({ force: false });
    }
  }

  function onDragEnter() {
    dragDepth += 1;
    isDragging = true;
    stopToRest();
  }

  function onDragLeave(e) {
    if (!e || !e.relatedTarget) {
      resetDragState();
      return;
    }
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) {
      isDragging = false;
    }
  }

  function onDragEnd() {
    resetDragState();
  }

  function onResize() {
    if (!active || !container) return;
    const okViewport = readViewport();
    if (!okViewport) {
      cancelFrame();
      container.hidden = true;
      setSpriteImage(false);
      return;
    }
    if (!doc || !doc.hidden) {
      container.hidden = false;
      promoteTopLayer({ force: false });
    }
    if (!reducedMotion) {
      x = clamp(x, EDGE_PAD, Math.max(EDGE_PAD, vw - SPRITE_SIZE - EDGE_PAD));
      y = clamp(y, EDGE_PAD, Math.max(EDGE_PAD, vh - SPRITE_SIZE - EDGE_PAD));
      applyTransform();
    }
  }

  function applyReducedMotionMode() {
    reducedMotion = readReducedMotion();
    if (!active || !container) return;
    container.classList.toggle("is-reduced-motion", reducedMotion);
    if (reducedMotion) {
      cancelFrame();
      state = doc && doc.hidden ? "dormant" : "resting";
      setSpriteImage(false);
      container.style.removeProperty("transform");
      if (imgEl) imgEl.classList.remove("is-flipped");
    } else {
      x = clamp(x || (vw - 64), EDGE_PAD, Math.max(EDGE_PAD, vw - SPRITE_SIZE - EDGE_PAD));
      y = clamp(y || (vh - 60), EDGE_PAD, Math.max(EDGE_PAD, vh - SPRITE_SIZE - EDGE_PAD));
      applyTransform();
    }
  }

  function bindRuntimeListeners() {
    if (listenersBound || !win || !doc) return;
    listenersBound = true;
    win.addEventListener("pointermove", onPointerMove, { passive: true });
    doc.addEventListener("pointerleave", onLeave, { passive: true });
    win.addEventListener("mouseout", onMouseOut, { passive: true });
    win.addEventListener("blur", onBlur);
    doc.addEventListener("visibilitychange", onVisibilityChange);
    win.addEventListener("dragenter", onDragEnter, { passive: true });
    win.addEventListener("dragleave", onDragLeave, { passive: true });
    win.addEventListener("dragend", onDragEnd, { passive: true });
    win.addEventListener("drop", onDragEnd, { passive: true });
    win.addEventListener("resize", onResize, { passive: true });

    if (typeof win.matchMedia === "function") {
      mediaQuery = win.matchMedia("(prefers-reduced-motion: reduce)");
      if (typeof mediaQuery.addEventListener === "function") {
        mediaQuery.addEventListener("change", applyReducedMotionMode);
      } else if (typeof mediaQuery.addListener === "function") {
        mediaQuery.addListener(applyReducedMotionMode);
      }
    }
    if (typeof global.MutationObserver === "function" && doc.documentElement) {
      attrObserver = new global.MutationObserver(applyReducedMotionMode);
      attrObserver.observe(doc.documentElement, { attributes: true, attributeFilter: ["data-reduced-motion"] });
    }
  }

  function unbindRuntimeListeners() {
    if (!listenersBound || !win || !doc) return;
    listenersBound = false;
    win.removeEventListener("pointermove", onPointerMove);
    doc.removeEventListener("pointerleave", onLeave);
    win.removeEventListener("mouseout", onMouseOut);
    win.removeEventListener("blur", onBlur);
    doc.removeEventListener("visibilitychange", onVisibilityChange);
    win.removeEventListener("dragenter", onDragEnter);
    win.removeEventListener("dragleave", onDragLeave);
    win.removeEventListener("dragend", onDragEnd);
    win.removeEventListener("drop", onDragEnd);
    win.removeEventListener("resize", onResize);

    if (mediaQuery) {
      if (typeof mediaQuery.removeEventListener === "function") {
        mediaQuery.removeEventListener("change", applyReducedMotionMode);
      } else if (typeof mediaQuery.removeListener === "function") {
        mediaQuery.removeListener(applyReducedMotionMode);
      }
      mediaQuery = null;
    }
    if (attrObserver) {
      attrObserver.disconnect();
      attrObserver = null;
    }
  }

  function applyState() {
    resetDragState();
    currentPref = getPreference();
    if (isExcludedRole() || isNonVisualTestEnv() || currentPref === "off") {
      cancelFrame();
      unbindRuntimeListeners();
      destroyDom();
      active = false;
      state = "off";
      walkSrc = "";
      restSrc = "";
      return;
    }

    const assets = resolveAssets(currentPref);
    if (!assets) {
      cancelFrame();
      unbindRuntimeListeners();
      destroyDom();
      active = false;
      state = "off";
      return;
    }

    walkSrc = assets.walk;
    restSrc = assets.rest;

    if (!ensureDom()) return;
    bindRuntimeListeners();
    active = true;
    reducedMotion = readReducedMotion();
    const okViewport = readViewport();

    const maxX = Math.max(EDGE_PAD, vw - SPRITE_SIZE - EDGE_PAD);
    const maxY = Math.max(EDGE_PAD, vh - SPRITE_SIZE - EDGE_PAD);
    if (!hasPointer && x === 0 && y === 0) {
      x = clamp(vw - 64, EDGE_PAD, maxX);
      y = clamp(vh - 60, EDGE_PAD, maxY);
    } else {
      x = clamp(x, EDGE_PAD, maxX);
      y = clamp(y, EDGE_PAD, maxY);
    }

    container.classList.toggle("is-reduced-motion", reducedMotion);
    container.hidden = !okViewport || !!(doc && doc.hidden);
    cancelFrame();
    state = doc && doc.hidden ? "dormant" : "resting";
    setSpriteImage(false);
    if (reducedMotion) {
      container.style.removeProperty("transform");
      if (imgEl) imgEl.classList.remove("is-flipped");
    } else {
      applyTransform();
    }
    if (!container.hidden) {
      promoteTopLayer({ force: false });
    }
  }

  function setPreference(value) {
    const normalized = normalizePref(value);
    safeStorageSet(STORAGE_KEY, normalized);
    applyState();
    emitChange();
    return normalized;
  }

  async function importCustomGif(file) {
    if (!file || typeof file.size !== "number") {
      throw new Error("Please select a GIF file.");
    }
    if (file.size <= 0) {
      throw new Error("Selected GIF file is empty.");
    }
    if (file.size > MAX_CUSTOM_GIF_BYTES) {
      throw new Error("GIF must be 512 KiB or smaller.");
    }
    const headerBuf = await file.slice(0, 6).arrayBuffer();
    const headerBytes = new Uint8Array(headerBuf);
    if (!hasGifMagic(headerBytes)) {
      throw new Error("Invalid GIF file. Only GIF87a and GIF89a images are supported.");
    }
    const fullBuf = await file.arrayBuffer();
    const fullBytes = new Uint8Array(fullBuf);
    if (fullBytes.length > MAX_CUSTOM_GIF_BYTES) {
      throw new Error("GIF must be 512 KiB or smaller.");
    }
    const walkDataUrl = "data:image/gif;base64," + bytesToBase64(fullBytes);
    const restDataUrl = await extractStaticFirstFrame(walkDataUrl);
    const name = typeof file.name === "string" && file.name.trim() ? file.name.trim().slice(0, 80) : "custom.gif";
    const payload = { walkDataUrl, restDataUrl, name };
    if (!safeStorageSet(CUSTOM_STORAGE_KEY, JSON.stringify(payload))) {
      throw new Error("Could not save custom GIF to local storage.");
    }
    const nextPref = setPreference("custom");
    return { pref: nextPref, custom: payload };
  }

  function removeCustomGif() {
    const wasCustom = getPreference() === "custom";
    safeStorageRemove(CUSTOM_STORAGE_KEY);
    if (wasCustom) {
      return setPreference(DEFAULT_PREF);
    }
    applyState();
    emitChange();
    return getPreference();
  }

  function syncFromStorage() {
    applyState();
    emitChange();
  }

  if (win && !isExcludedRole()) {
    win.addEventListener("storage", (e) => {
      if (!e || !e.key || e.key === STORAGE_KEY || e.key === CUSTOM_STORAGE_KEY) {
        syncFromStorage();
      }
    });
    win.addEventListener("focus", () => {
      const next = getPreference();
      const assets = resolveAssets(next);
      if (next !== currentPref || (assets && (assets.walk !== walkSrc || assets.rest !== restSrc))) {
        syncFromStorage();
      }
    });
  }

  function onChange(fn) {
    if (typeof fn !== "function") return () => {};
    changeListeners.add(fn);
    return () => changeListeners.delete(fn);
  }

  function getDebugState() {
    return {
      pref: currentPref,
      active,
      state,
      rafId,
      frameCount,
      listenersBound,
      x,
      y,
      facingLeft,
      isDragging,
      reducedMotion,
      hidden: container ? !!container.hidden : true,
      src: imgEl ? (imgEl.getAttribute("src") || "") : "",
      isWalkSrc,
      hasCustom: !!readCustomGif(),
      popoverOpen: !!(container && typeof container.matches === "function" && container.matches(":popover-open")),
    };
  }

  global.morrowCursorCompanion = {
    STORAGE_KEY,
    CUSTOM_STORAGE_KEY,
    BUILTIN_PETS,
    MAX_CUSTOM_GIF_BYTES,
    SUGGESTED_PROMPT,
    getPreference,
    setPreference,
    getCustomGif: readCustomGif,
    importCustomGif,
    removeCustomGif,
    promoteTopLayer,
    refresh: applyState,
    onChange,
    getDebugState,
  };

  if (doc) {
    if (doc.readyState === "loading") {
      doc.addEventListener("DOMContentLoaded", applyState, { once: true });
    } else {
      applyState();
    }
  }
})(typeof window !== "undefined" ? window : globalThis);
