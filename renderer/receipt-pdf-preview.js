const stage = document.getElementById("stage");
const stageBusy = document.getElementById("stage-busy");
const pages = document.getElementById("pages");
const save = document.getElementById("save");
const close = document.getElementById("cancel");
const status = document.getElementById("status");
const preview = new AbortController();
const api = window.receiptPdf;

const LOOK_SYNC_KEY = "morrow.lookSync";
const REDUCED_MOTION_KEY = "morrow.reducedMotion";
let lastLookSyncStamp = 0;

function readStorageItem(key) {
  try {
    if (typeof localStorage === "undefined" || !localStorage) return null;
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function parseLookSync(raw) {
  if (!raw) return null;
  try {
    const parsed = typeof raw === "string" ? JSON.parse(raw) : raw;
    return parsed && typeof parsed === "object" ? parsed : null;
  } catch {
    return null;
  }
}

function normalizeTheme(value) {
  if (typeof value !== "string") return null;
  const mode = value.trim().toLowerCase();
  if (mode === "dark") return "dark";
  if (mode === "light") return "light";
  return null;
}

function parseReducedMotionValue(value) {
  if (value === true || value === 1) return true;
  if (value === false || value === 0) return false;
  if (typeof value === "string") {
    const normalized = value.trim().toLowerCase();
    if (normalized === "1" || normalized === "true" || normalized === "reduce" || normalized === "on") return true;
    if (normalized === "0" || normalized === "false" || normalized === "no-preference" || normalized === "off") return false;
  }
  return null;
}

function applyTheme(theme) {
  const root = document.documentElement;
  if (!root?.dataset) return;
  if (theme === "dark" || theme === "light") root.dataset.theme = theme;
  else delete root.dataset.theme;
}

function applyReducedMotion(enabled) {
  const root = document.documentElement;
  if (!root?.dataset) return;
  if (enabled) root.dataset.reducedMotion = "1";
  else delete root.dataset.reducedMotion;
}

function applyLookSyncPayload(raw, { allowMissingClear = false } = {}) {
  if (raw == null) {
    if (allowMissingClear) {
      lastLookSyncStamp = 0;
      applyTheme(null);
      if (parseReducedMotionValue(readStorageItem(REDUCED_MOTION_KEY)) === null) {
        applyReducedMotion(false);
      }
    }
    return;
  }
  const parsed = parseLookSync(raw);
  if (!parsed) return;
  if (typeof parsed.t === "number" && parsed.t < lastLookSyncStamp) return;
  if (typeof parsed.t === "number") lastLookSyncStamp = parsed.t;
  if ("theme" in parsed) applyTheme(normalizeTheme(parsed.theme));
  if ("reducedMotion" in parsed && readStorageItem(REDUCED_MOTION_KEY) === null) {
    const flag = parseReducedMotionValue(parsed.reducedMotion);
    if (flag !== null) applyReducedMotion(flag);
  }
}

function syncReducedMotionFromStorage({ allowMissingClear = false } = {}) {
  const raw = readStorageItem(REDUCED_MOTION_KEY);
  if (raw !== null) {
    const flag = parseReducedMotionValue(raw);
    if (flag !== null) {
      applyReducedMotion(flag);
      return;
    }
  }
  const look = parseLookSync(readStorageItem(LOOK_SYNC_KEY));
  if (look && "reducedMotion" in look) {
    const flag = parseReducedMotionValue(look.reducedMotion);
    if (flag !== null) {
      applyReducedMotion(flag);
      return;
    }
  }
  if (allowMissingClear) applyReducedMotion(false);
}

function syncAppearanceFromStorage({ allowMissingClear = false } = {}) {
  applyLookSyncPayload(readStorageItem(LOOK_SYNC_KEY), { allowMissingClear });
  syncReducedMotionFromStorage({ allowMissingClear });
}

function onStorageSync(event) {
  if (!event || event.key === null) {
    lastLookSyncStamp = 0;
    applyTheme(null);
    applyReducedMotion(false);
    syncAppearanceFromStorage({ allowMissingClear: true });
    return;
  }
  if (event.key === LOOK_SYNC_KEY) {
    applyLookSyncPayload(event.newValue, { allowMissingClear: true });
    return;
  }
  if (event.key === REDUCED_MOTION_KEY) {
    if (event.newValue !== null) {
      const flag = parseReducedMotionValue(event.newValue);
      if (flag !== null) {
        applyReducedMotion(flag);
        return;
      }
    }
    const look = parseLookSync(readStorageItem(LOOK_SYNC_KEY));
    const fallback = look && "reducedMotion" in look ? parseReducedMotionValue(look.reducedMotion) : null;
    applyReducedMotion(fallback === true);
  }
}

function onWindowFocus() {
  syncAppearanceFromStorage({ allowMissingClear: false });
}

syncAppearanceFromStorage({ allowMissingClear: false });
window.addEventListener("storage", onStorageSync, { signal: preview.signal });
window.addEventListener("focus", onWindowFocus, { signal: preview.signal });

function hideStageBusy() {
  if (stageBusy) stageBusy.hidden = true;
}

close.addEventListener("click", () => { void api.cancel(); });
window.addEventListener("keydown", event => {
  if (event.key === "Escape" && !event.isComposing && event.keyCode !== 229 && !event.defaultPrevented) void api.cancel();
}, { signal: preview.signal });
window.addEventListener("pagehide", () => {
  hideStageBusy();
  preview.abort();
  if (typeof window.removeEventListener === "function") {
    window.removeEventListener("storage", onStorageSync);
    window.removeEventListener("focus", onWindowFocus);
  }
}, { once: true });

const actions = save.parentElement;
let retryButton = null;
let rendering = false;
let cachedPdfBytes = null;

function focusRetryIfNeeded() {
  if (!retryButton || retryButton.hidden || retryButton.disabled || typeof retryButton.focus !== "function") return;
  const active = document.activeElement;
  const onInteractiveControl = Boolean(
    active
    && active !== document.body
    && active !== document.documentElement
    && active !== save
    && !active.disabled
    && !active.hidden
    && (active.tagName === "BUTTON" || active.tagName === "INPUT" || active.tagName === "A" || active.tagName === "SELECT" || active.tagName === "TEXTAREA"),
  );
  if (!onInteractiveControl) {
    try { retryButton.focus(); } catch { /* ignore focus errors in minimal DOM */ }
  }
}

function setRetryVisible(visible) {
  if (!visible) {
    if (retryButton) retryButton.hidden = true;
    return;
  }
  if (!retryButton && actions) {
    retryButton = document.createElement("button");
    retryButton.id = "retry";
    retryButton.type = "button";
    retryButton.textContent = "Retry";
    retryButton.addEventListener("click", () => { void render(); });
    actions.insertBefore(retryButton, save);
  }
  if (retryButton) {
    retryButton.hidden = false;
    retryButton.disabled = false;
  }
}

save.addEventListener("click", async () => {
  if (save.disabled) return;
  save.disabled = true;
  save.setAttribute("aria-busy", "true");
  status.textContent = "Saving PDF…";
  try {
    const result = await api.save();
    if (result?.error) status.textContent = result.error;
    else if (result?.cancelled || result?.canceled) status.textContent = "";
    else if (result && (result.ok === true || result.saved === true || typeof result.path === "string")) {
      status.textContent = "PDF saved.";
    } else status.textContent = "";
  } catch {
    status.textContent = "The PDF could not be saved. Try again.";
  } finally {
    save.removeAttribute("aria-busy");
    save.disabled = false;
  }
});

async function render() {
  if (rendering || preview.signal.aborted) return;
  rendering = true;
  setRetryVisible(false);
  save.disabled = true;
  status.textContent = "Preparing preview…";
  if (stageBusy) stageBusy.hidden = false;
  pages.classList.remove("is-revealed");
  pages.replaceChildren();
  try {
    if (!cachedPdfBytes) {
      const data = await api.bytes();
      if (!data?.byteLength) throw new Error("No PDF bytes");
      cachedPdfBytes = data instanceof Uint8Array
        ? data.slice()
        : ArrayBuffer.isView(data)
          ? new Uint8Array(data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength))
          : new Uint8Array(data).slice();
    }
    let firstPage = false;
    await window.morrowPdf.render({
      data: cachedPdfBytes.slice(),
      pages,
      stage,
      signal: preview.signal,
      onFirstPage() {
        firstPage = true;
        hideStageBusy();
        pages.classList.add("is-revealed");
      },
    });
    if (preview.signal.aborted) return;
    if (!firstPage || !await api.ready()) throw new Error("No PDF preview");
    status.textContent = "";
    save.disabled = false;
  } catch {
    hideStageBusy();
    if (!preview.signal.aborted) {
      status.textContent = "The PDF could not be previewed. Try again or close this window.";
      setRetryVisible(true);
      focusRetryIfNeeded();
    }
  } finally {
    rendering = false;
  }
}
void render();
