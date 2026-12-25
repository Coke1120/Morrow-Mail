const stage = document.getElementById("stage");
const stageBusy = document.getElementById("stage-busy");
const pages = document.getElementById("pages");
const save = document.getElementById("save");
const close = document.getElementById("cancel");
const status = document.getElementById("status");
const preview = new AbortController();
const api = window.receiptPdf;

function hideStageBusy() {
  if (stageBusy) stageBusy.hidden = true;
}

close.addEventListener("click", () => { void api.cancel(); });
window.addEventListener("keydown", event => {
  if (event.key === "Escape" && !event.isComposing && event.keyCode !== 229 && !event.defaultPrevented) void api.cancel();
});
window.addEventListener("pagehide", () => {
  hideStageBusy();
  preview.abort();
}, { once: true });

const actions = save.parentElement;
let retryButton = null;
let rendering = false;
let cachedPdfBytes = null;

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
    }
  } finally {
    rendering = false;
  }
}
void render();
