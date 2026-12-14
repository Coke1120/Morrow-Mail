import { animate, stagger } from "motion";

const media = window.matchMedia("(prefers-reduced-motion: reduce)");
const boundChrome = new WeakSet();
const pulseTimers = new WeakMap();
const SKIP_BUTTON_PULSE = "button.message, button.folder, button.favorite-folder, button.account, button.thread-item, button.sender-history-row, button.calendar-search-result, button.calendar-event, button.agenda-item, button.mini-day, button.provider-row, button.move-node, .mail-list-columns button";
let sequence = 0;

function reduced() {
  return media.matches;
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
  try { return finish(el, value, animate(el, keyframes, options)); }
  catch { reset(el); return Promise.resolve(); }
}

media.addEventListener("change", () => {
  if (reduced()) {
    document.querySelectorAll("[data-motion]").forEach(reset);
    document.querySelectorAll(".is-btn-activated").forEach((el) => el.classList.remove("is-btn-activated"));
  }
});

function whenDone(animation, ms) {
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, ms);
    Promise.resolve(animation && animation.finished).then(() => {
      clearTimeout(timer);
      resolve();
    }, () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

function finish(el, value, animation) {
  return whenDone(animation, 220).finally(() => {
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
  if (!el) return;
  if (reduced() || document.hidden) {
    clearStyles(el);
    return;
  }
  const value = token(el);
  finish(el, value, animate(el, { opacity: [0, 1], y: [8, 0] }, { duration: 0.16 }));
}

function dialogIn(dialog) {
  if (!dialog) return;
  if (reduced() || document.hidden) {
    clearStyles(dialog);
    return;
  }
  const value = token(dialog);
  finish(dialog, value, animate(dialog, { opacity: [0, 1], y: [8, 0] }, { duration: 0.16 }));
}

function dialogOut(dialog) {
  if (!dialog || reduced()) return Promise.resolve();
  // New token so the open animation does not clear styles before close.
  token(dialog);
  try {
    return whenDone(animate(dialog, { opacity: 0, y: 6 }, { duration: 0.12 }), 240);
  } catch {
    return Promise.resolve();
  }
}

function wantsCloseMotion() {
  return !reduced();
}

function fadePane(el, axis) {
  if (!el || reduced() || el.hidden) return;
  const value = token(el);
  const from = axis === "x" ? { opacity: [0, 1], x: [-10, 0] } : { opacity: [0, 1], y: [8, 0] };
  finish(el, value, animate(el, from, { duration: 0.16 }));
}

function sections(nodes) {
  const list = Array.prototype.slice.call(nodes || [], 0, 8).filter((el) => el && !el.hidden);
  if (!list.length || reduced()) return;
  // A short shared transition avoids hiding later sections for half a second.
  list.forEach((el) => run(el, { opacity: [0.65, 1], y: [4, 0] }, { duration: 0.12 }));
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
  return run(body, { opacity: [0.65, 1], y: [3, 0] }, { duration: 0.12 });
}

function pulseButton(el) {
  if (!el || el.nodeType !== 1 || reduced() || el.disabled || el.getAttribute("aria-disabled") === "true") return;
  if (typeof el.matches === "function" && el.matches(SKIP_BUTTON_PULSE)) return;
  const previousTimer = pulseTimers.get(el);
  if (previousTimer) clearTimeout(previousTimer);
  el.classList.remove("is-btn-activated");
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
  host.addEventListener("click", (event) => {
    const target = event.target && typeof event.target.closest === "function"
      ? event.target.closest("button")
      : null;
    if (target) pulseButton(target);
  }, true);
}

if (typeof document !== "undefined") {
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
  wantsCloseMotion,
  bindChrome,
  pulse: pulseButton,
  fadePane,
  sections,
  fold,
  reduced,
};
