import { animate, stagger, spring } from "motion";

const media = typeof window !== "undefined" && typeof window.matchMedia === "function"
  ? window.matchMedia("(prefers-reduced-motion: reduce)")
  : { matches: false, addEventListener() {} };
const boundChrome = new WeakSet();
const pulseTimers = new WeakMap();
const activePressed = new WeakMap();
const pendingReleases = new WeakMap();
const modalCloseGen = new WeakMap();
const modalClosePromise = new WeakMap();
const modalCloseWatcher = new WeakSet();
const SKIP_BUTTON_PULSE = "button.message, button.folder, button.favorite-folder, button.account, button.thread-item, button.sender-history-row, button.calendar-search-result, button.calendar-event, button.agenda-item, button.mini-day, button.provider-row, button.move-node, .mail-list-columns button";
const SUBTLE_MENU_PULSE = ".mail-view-menu button, .mail-column-menu button, .organize-menu button.menuitem, .recipient-suggest button, #reader .compact-menu button, .compose-translate-context";
let sequence = 0;

function reduced() {
  return media.matches || (typeof document !== "undefined" && document.documentElement?.dataset?.reducedMotion === "1");
}

function token(el) {
  const value = String(++sequence);
  el.dataset.motion = value;
  return value;
}

function clearStyles(el) {
  if (el.getAnimations) {
    for (const animation of el.getAnimations()) animation.cancel();
  }
  el.style.opacity = "";
  el.style.transform = "";
  el.style.transformOrigin = "";
  el.style.scale = "";
}

function reset(el) {
  if (!el) return;
  delete el.dataset.motion;
  clearStyles(el);
  if (el.classList.contains("fold-panel") || el.classList.contains("agent-tools-body")) {
    el.style.height = "";
    el.style.overflow = "";
  }
}

function run(el, keyframes, options) {
  reset(el);
  if (!el || reduced()) return Promise.resolve();
  const value = token(el);
  try { return finish(el, value, animate(el, keyframes, options), finishTimeoutMs(options)); }
  catch { reset(el); return Promise.resolve(); }
}

function clearActiveMotion() {
  if (!reduced() || typeof document === "undefined" || typeof document.querySelectorAll !== "function") return;
  document.querySelectorAll("[data-motion]").forEach(reset);
  document.querySelectorAll(".is-btn-activated").forEach((el) => {
    const timer = pulseTimers.get(el);
    if (timer) {
      clearTimeout(timer);
      pulseTimers.delete(el);
    }
    el.classList.remove("is-btn-activated");
  });
}

media.addEventListener("change", clearActiveMotion);

const ReducedMotionObserver = typeof MutationObserver === "function"
  ? MutationObserver
  : (typeof window !== "undefined" && typeof window.MutationObserver === "function" ? window.MutationObserver : null);
if (ReducedMotionObserver && typeof document !== "undefined" && document.documentElement) {
  const reducedMotionObserver = new ReducedMotionObserver(clearActiveMotion);
  reducedMotionObserver.observe(document.documentElement, {
    attributes: true,
    attributeFilter: ["data-reduced-motion"],
  });
}

function whenDone(animation, ms) {
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, ms);
    let finished;
    try {
      finished = animation && animation.finished;
    } catch {
      clearTimeout(timer);
      resolve();
      return;
    }
    Promise.resolve(finished).then(() => {
      clearTimeout(timer);
      resolve();
    }, () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

function finishTimeoutMs(options) {
  const base = options && (options.duration || options.visualDuration);
  const delay = options && options.delay;
  const total = ((Number.isFinite(base) ? base : 0.25) + (Number.isFinite(delay) ? delay : 0)) * 1000;
  return Math.max(600, Math.ceil(total) + 300);
}

function finish(el, value, animation, timeoutMs = 600) {
  return whenDone(animation, timeoutMs).finally(() => {
    if (el.dataset.motion !== value) return;
    clearStyles(el);
    delete el.dataset.motion;
  });
}

// Only the first screen enters; cache refreshes and selection retain their rows.
function rows(nodes) {
  const list = Array.prototype.slice.call(nodes || [], 0, 12);
  if (!list.length || reduced()) return;
  const delay = stagger(0.004);
  list.forEach((el, i) => run(el, { opacity: [0, 1], y: [3, 0] }, { duration: 0.12, delay: delay(i, list.length) }));
}

function prepare(el) {
  if (!el || reduced() || document.hidden) return;
  el.style.opacity = "0";
}

function enter(el) {
  if (!el) return Promise.resolve();
  if (reduced() || document.hidden) {
    clearStyles(el);
    return Promise.resolve();
  }
  const value = token(el);
  try {
    return finish(el, value, animate(el, { opacity: [0, 1], y: [8, 0] }, { duration: 0.16 }));
  } catch {
    reset(el);
    return Promise.resolve();
  }
}

function dialogIn(dialog) {
  if (!dialog) return Promise.resolve();
  if (reduced() || document.hidden) {
    clearStyles(dialog);
    return Promise.resolve();
  }
  clearStyles(dialog);
  const value = token(dialog);
  const options = {
    type: spring,
    visualDuration: 0.22,
    bounce: 0.06,
    opacity: { duration: 0.15, ease: [0.22, 1, 0.36, 1] },
  };
  try {
    if (typeof dialog.animate === "function") {
      dialog.animate(
        [{ opacity: 0 }, { opacity: 1 }],
        { duration: 150, easing: "cubic-bezier(0.22, 1, 0.36, 1)", pseudoElement: "::backdrop" },
      );
    }
  } catch { /* pseudoElement ::backdrop animation may be unsupported */ }
  try {
    return finish(
      dialog,
      value,
      animate(dialog, { opacity: [0, 1], y: [6, 0], scale: [0.975, 1] }, options),
      finishTimeoutMs(options),
    );
  } catch {
    reset(dialog);
    return Promise.resolve();
  }
}

function dialogOut(dialog) {
  if (!dialog || reduced() || document.hidden) return Promise.resolve();
  if (dialog.getAnimations) {
    for (const animation of dialog.getAnimations()) animation.cancel();
  }
  // New token so the open animation does not clear styles before close.
  token(dialog);
  try {
    if (typeof dialog.animate === "function") {
      dialog.animate(
        [{ opacity: 1 }, { opacity: 0 }],
        { duration: 110, easing: "cubic-bezier(0.32, 0, 0.67, 0)", pseudoElement: "::backdrop" },
      );
    }
  } catch { /* pseudoElement ::backdrop animation may be unsupported */ }
  try {
    return whenDone(
      animate(dialog, { opacity: 0, y: 4, scale: 0.975 }, { duration: 0.12, ease: [0.32, 0, 0.67, 0] }),
      240,
    );
  } catch {
    return Promise.resolve();
  }
}

function clearModalMotion(dialog) {
  if (!dialog) return;
  reset(dialog);
  delete dialog.dataset.closing;
}

function cancelModalClose(dialog) {
  if (!dialog) return;
  modalCloseGen.set(dialog, (modalCloseGen.get(dialog) || 0) + 1);
  modalClosePromise.delete(dialog);
  clearModalMotion(dialog);
}

function ensureModalCloseWatcher(dialog) {
  if (!dialog || modalCloseWatcher.has(dialog) || typeof dialog.addEventListener !== "function") return;
  modalCloseWatcher.add(dialog);
  dialog.addEventListener("close", () => {
    if (!dialog.open) cancelModalClose(dialog);
  });
}

function openModal(dialog) {
  if (!dialog) return;
  ensureModalCloseWatcher(dialog);
  if (dialog.open) {
    if (dialog.dataset.closing !== "1") return;
    cancelModalClose(dialog);
    if (typeof window !== "undefined") window.morrowCompactMail?.closePanels?.();
    dialogIn(dialog);
    return;
  }
  if (dialog.dataset.closing === "1") {
    cancelModalClose(dialog);
  }
  if (typeof window !== "undefined") window.morrowCompactMail?.closePanels?.();
  prepare(dialog);
  dialog.showModal();
  dialogIn(dialog);
}

function closeModal(dialog, options) {
  if (!dialog || !dialog.open) return Promise.resolve();
  ensureModalCloseWatcher(dialog);
  if (options?.immediate) {
    cancelModalClose(dialog);
    if (dialog.open) dialog.close();
    return Promise.resolve();
  }
  if (dialog.dataset.closing === "1") {
    return modalClosePromise.get(dialog) || Promise.resolve();
  }
  if (!wantsCloseMotion() || document.hidden) {
    cancelModalClose(dialog);
    if (dialog.open) dialog.close();
    return Promise.resolve();
  }
  const generation = (modalCloseGen.get(dialog) || 0) + 1;
  modalCloseGen.set(dialog, generation);
  dialog.dataset.closing = "1";
  const pending = dialogOut(dialog).then(() => {
    if (modalCloseGen.get(dialog) !== generation) return;
    if (dialog.open) dialog.close();
    clearModalMotion(dialog);
  }).finally(() => {
    if (modalClosePromise.get(dialog) === pending) modalClosePromise.delete(dialog);
  });
  modalClosePromise.set(dialog, pending);
  return pending;
}

function menuIn(el, origin = "top") {
  if (!el) return Promise.resolve();
  if (reduced() || document.hidden) {
    reset(el);
    return Promise.resolve();
  }
  const offset = origin === "bottom" ? 5 : -5;
  return run(
    el,
    { opacity: [0, 1], y: [offset, 0], scale: [0.965, 1] },
    {
      type: spring,
      visualDuration: 0.17,
      bounce: 0.08,
      opacity: { duration: 0.12, ease: [0.22, 1, 0.36, 1] },
    },
  );
}

function swapContent(el, options) {
  if (!el) return Promise.resolve();
  reset(el);
  if (reduced() || document.hidden || el.hidden) {
    clearStyles(el);
    return Promise.resolve();
  }
  const offset = options && Number.isFinite(options.y) ? options.y : 3;
  const timing = options && Number.isFinite(options.duration)
    ? { duration: options.duration, ease: [0.22, 1, 0.36, 1] }
    : {
        type: spring,
        visualDuration: 0.16,
        bounce: 0.04,
        opacity: { duration: 0.13, ease: [0.22, 1, 0.36, 1] },
      };
  return run(el, { opacity: [0, 1], y: [offset, 0] }, timing);
}

function wantsCloseMotion() {
  return !reduced();
}

function fadePane(el, axis) {
  if (!el || reduced() || el.hidden) return Promise.resolve();
  const value = token(el);
  const from = axis === "x" ? { opacity: [0, 1], x: [-10, 0] } : { opacity: [0, 1], y: [8, 0] };
  try {
    return finish(el, value, animate(el, from, { type: spring, visualDuration: 0.17, bounce: 0.05 }));
  } catch {
    reset(el);
    return Promise.resolve();
  }
}

function sections(nodes) {
  const list = Array.prototype.slice.call(nodes || [], 0, 8).filter((el) => el && !el.hidden);
  if (!list.length || reduced()) return;
  // A short stagger keeps section blocks lively without hiding later panels.
  const delay = stagger(0.014);
  list.forEach((el, i) => run(el, { opacity: [0.55, 1], y: [5, 0] }, { duration: 0.16, delay: delay(i, list.length) }));
}

function fold(body, open) {
  if (!body) return Promise.resolve();
  reset(body);
  body.style.height = "";
  body.style.overflow = "";
  // Commit layout once. Animating height forces layout on every frame, and a
  // measured pixel height clips content that arrives later over IPC.
  body.hidden = !open;
  if (!open || reduced()) return Promise.resolve();
  return run(body, { opacity: [0.65, 1], y: [3, 0] }, { type: spring, visualDuration: 0.16, bounce: 0.05 });
}

function isInteractiveButton(el) {
  if (!el || el.nodeType !== 1 || el.disabled || el.getAttribute("aria-disabled") === "true") return false;
  return !(typeof el.matches === "function" && el.matches(SKIP_BUTTON_PULSE));
}

function isSubtleMenuButton(el) {
  return !!(typeof el?.matches === "function" && el.matches(SUBTLE_MENU_PULSE));
}

function cancelPendingRelease(el) {
  const cancel = el && pendingReleases.get(el);
  if (cancel) {
    cancel();
    pendingReleases.delete(el);
  }
}

function currentPressScale(el, fallback) {
  if (typeof getComputedStyle === "function") {
    const tf = getComputedStyle(el).transform;
    const match = tf && tf.match(/^matrix\(([^,]+),\s*0,\s*0,\s*([^,]+),/);
    if (match) {
      const sx = Number(match[1]);
      if (Number.isFinite(sx) && sx >= 0.8 && sx < 0.999) return sx;
    }
  }
  return fallback;
}

function pressDownButton(el) {
  if (!isInteractiveButton(el) || reduced()) return;
  cancelPendingRelease(el);
  const downScale = isSubtleMenuButton(el) ? 0.982 : 0.965;
  reset(el);
  token(el);
  try {
    animate(el, { scale: downScale }, { duration: 0.08 });
  } catch {
    reset(el);
  }
}

function releasePressButton(el) {
  if (!el || el.nodeType !== 1) return;
  cancelPendingRelease(el);
  if (reduced() || !el.isConnected) {
    reset(el);
    return;
  }
  const fromScale = currentPressScale(el, isSubtleMenuButton(el) ? 0.982 : 0.965);
  run(el, { scale: [fromScale, 1] }, { type: spring, visualDuration: 0.16, bounce: 0.12 });
}

function pulseButton(el) {
  if (!isInteractiveButton(el) || reduced()) return;
  cancelPendingRelease(el);
  const previousTimer = pulseTimers.get(el);
  if (previousTimer) clearTimeout(previousTimer);
  el.classList.remove("is-btn-activated");
  const subtle = isSubtleMenuButton(el);
  const fromScale = subtle ? 0.982 : 0.965;
  run(
    el,
    { scale: [fromScale, 1] },
    { type: spring, visualDuration: subtle ? 0.14 : 0.18, bounce: subtle ? 0.08 : 0.14 },
  );
  const start = () => {
    if (!el.isConnected || reduced()) return;
    el.classList.add("is-btn-activated");
    const timer = setTimeout(() => {
      el.classList.remove("is-btn-activated");
      if (pulseTimers.get(el) === timer) pulseTimers.delete(el);
    }, 260);
    pulseTimers.set(el, timer);
  };
  if (typeof requestAnimationFrame === "function") requestAnimationFrame(start);
  else start();
}

function bindChrome(root) {
  const host = root || document;
  if (!host || boundChrome.has(host) || typeof host.addEventListener !== "function") return;
  boundChrome.add(host);
  const releaseActive = (except) => {
    const current = activePressed.get(host);
    if (!current || (except && current === except)) return;
    activePressed.delete(host);
    releasePressButton(current);
  };
  const scheduleSafeRelease = (el) => {
    cancelPendingRelease(el);
    let settled = false;
    let rafId = 0;
    let timerId = 0;
    const cleanup = () => {
      if (settled) return;
      settled = true;
      if (rafId && typeof cancelAnimationFrame === "function") cancelAnimationFrame(rafId);
      if (timerId) clearTimeout(timerId);
    };
    const releaseIfUnclicked = () => {
      if (settled) return;
      cleanup();
      if (pendingReleases.get(el) === cleanup) pendingReleases.delete(el);
      if (activePressed.get(host) === el) {
        activePressed.delete(host);
        releasePressButton(el);
      }
    };
    pendingReleases.set(el, cleanup);
    if (typeof requestAnimationFrame === "function") rafId = requestAnimationFrame(releaseIfUnclicked);
    timerId = setTimeout(releaseIfUnclicked, 48);
  };
  host.addEventListener("pointerdown", (event) => {
    if (event.button && event.button !== 0 && event.pointerType !== "touch") return;
    const target = event.target && typeof event.target.closest === "function"
      ? event.target.closest("button")
      : null;
    releaseActive(target);
    if (!target || !isInteractiveButton(target)) return;
    activePressed.set(host, target);
    pressDownButton(target);
  }, true);
  const cancelTarget = typeof window !== "undefined" && typeof window.addEventListener === "function" ? window : host;
  cancelTarget.addEventListener("pointerup", (event) => {
    const current = activePressed.get(host);
    if (!current) return;
    const target = event.target && typeof event.target.closest === "function"
      ? event.target.closest("button")
      : null;
    if (target !== current || !isInteractiveButton(current)) {
      activePressed.delete(host);
      releasePressButton(current);
      return;
    }
    scheduleSafeRelease(current);
  }, true);
  cancelTarget.addEventListener("pointercancel", () => releaseActive(), true);
  cancelTarget.addEventListener("blur", () => releaseActive());
  host.addEventListener("click", (event) => {
    const target = event.target && typeof event.target.closest === "function"
      ? event.target.closest("button")
      : null;
    if (!target) return;
    cancelPendingRelease(target);
    const wasPressed = activePressed.get(host) === target;
    if (wasPressed) activePressed.delete(host);
    if (isInteractiveButton(target)) pulseButton(target);
    else if (wasPressed) releasePressButton(target);
  }, true);
}

if (typeof document !== "undefined") {
  if (document.documentElement) document.documentElement.dataset.motionJs = "1";
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => bindChrome(document), { once: true });
  } else {
    bindChrome(document);
  }
}

window.morrowMotion = {
  rows,
  reset,
  prepare,
  enter,
  dialogIn,
  dialogOut,
  openModal,
  closeModal,
  menuIn,
  swapContent,
  wantsCloseMotion,
  bindChrome,
  pulse: pulseButton,
  fadePane,
  sections,
  fold,
  reduced,
};
