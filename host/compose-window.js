// Compose BrowserWindows. Helpers stay free of Electron so plain Node checks can load them.
const TRANSLATE_SELECTION = "compose:translateSelection";
const CHANNELS = ["compose:open", "compose:pullSeed", "compose:allowClose", "compose:setTitle", TRANSLATE_SELECTION];
const MAX_SEED_CHARS = 8000000;
const resumedDraftOwners = new WeakMap();

function getResumedDraftOwner(contents) {
  const entry = resumedDraftOwners.get(contents);
  if (!entry || entry.win.isDestroyed() || contents.isDestroyed?.()) return null;
  return entry.owner;
}

function composeWindowTitle(seed) {
  const raw = seed && typeof seed.title === "string" ? seed.title.trim() : "";
  const title = (raw || "New message").slice(0, 180);
  return title + " — Morrow Mail";
}

function sanitizeComposeSeed(seed) {
  if (seed == null) return {};
  if (typeof seed !== "object" || Array.isArray(seed)) {
    throw new Error("Compose could not be opened.");
  }
  let text;
  try {
    text = JSON.stringify(seed);
  } catch {
    throw new Error("That message could not be opened in a compose window.");
  }
  if (typeof text !== "string") {
    throw new Error("That message could not be opened in a compose window.");
  }
  if (text.length > MAX_SEED_CHARS) {
    throw new Error("That message is too large to open in a compose window.");
  }
  return JSON.parse(text);
}

function composeWindowBounds(parentBounds, index, workArea) {
  const shift = (Math.max(0, Number(index) || 0) % 6) * 28;
  const bounds = { width: 1200, height: 900, minWidth: 720, minHeight: 560 };
  if (parentBounds && Number.isFinite(parentBounds.x) && Number.isFinite(parentBounds.y)) {
    bounds.x = Math.round(parentBounds.x + 48 + shift);
    bounds.y = Math.round(parentBounds.y + 48 + shift);
  }
  if (workArea && [workArea.x, workArea.y, workArea.width, workArea.height].every(Number.isFinite)
    && workArea.width > 0 && workArea.height > 0) {
    const inset = Math.min(16, Math.floor((Math.min(workArea.width, workArea.height) - 1) / 2));
    const left = Math.round(workArea.x + inset);
    const top = Math.round(workArea.y + inset);
    const width = Math.max(1, Math.floor(workArea.width - inset * 2));
    const height = Math.max(1, Math.floor(workArea.height - inset * 2));
    bounds.width = Math.min(bounds.width, width);
    bounds.height = Math.min(bounds.height, height);
    bounds.minWidth = Math.min(bounds.minWidth, bounds.width);
    bounds.minHeight = Math.min(bounds.minHeight, bounds.height);
    bounds.x = Math.max(left, Math.min(left + width - bounds.width,
      bounds.x == null ? left + Math.floor((width - bounds.width) / 2) : bounds.x));
    bounds.y = Math.max(top, Math.min(top + height - bounds.height,
      bounds.y == null ? top + Math.floor((height - bounds.height) / 2) : bounds.y));
  }
  return bounds;
}

function createComposeHost(options) {
  const { BrowserWindow, ipcMain, shell, Menu, screen } = require("electron");
  const opts = options || {};
  const records = new Map();
  let attachmentPromises;
  function getAttachmentPromises() {
    if (!attachmentPromises) {
      attachmentPromises = require("../renderer/compose-attachment-promises").createRequestHandler({
        status: () => require("./ai-consent").getConsent().status(),
        complete: (messages, options) => require("./update-quiescence").gate.run(() => require("./openai-client").complete(messages, options)),
        token: require("node:crypto").randomUUID,
      });
    }
    return attachmentPromises;
  }

  function parentBounds(opener) {
    for (const parent of [opener, typeof opts.getParent === "function" ? opts.getParent() : null]) {
      if (!parent || typeof parent.isDestroyed !== "function" || parent.isDestroyed()) continue;
      try { return parent.getBounds(); } catch { /* Try the mail window instead. */ }
    }
    return null;
  }

  function backgroundColor() {
    const value = opts.backgroundColor;
    if (typeof value === "function") return value();
    return value || "#e7f0e4";
  }

  function preloadFile() {
    const value = opts.preloadFile;
    return typeof value === "function" ? value() : value;
  }

  function mode() {
    return typeof opts.mode === "function" ? opts.mode() : opts.mode;
  }

  function openWindow(seed, opener, fromShell) {
    const clean = sanitizeComposeSeed(seed);
    const owner = fromShell ? opts.resolveResumedDraftOwner?.(clean) : null;
    if (owner) clean.draftBodyEpoch = owner.bodyEpoch;
    else delete clean?.draftBodyEpoch;
    let index = 0;
    for (const record of records.values()) {
      if (record.win && !record.win.isDestroyed()) index += 1;
    }
    const parent = parentBounds(opener);
    let workArea;
    try {
      if (parent) workArea = screen.getDisplayMatching(parent).workArea;
    } catch { /* A closing opener may no longer have a display. */ }
    if (!workArea) {
      try { workArea = screen.getPrimaryDisplay().workArea; } catch { /* Keep a usable default. */ }
    }
    const bounds = composeWindowBounds(parent, index, workArea);
    // No parent and no modal: the mail window stays usable, and a compose window
    // does not hide when the shell hides.
    const win = new BrowserWindow({
      ...bounds,
      title: composeWindowTitle(clean),
      icon: opts.icon,
      backgroundColor: backgroundColor(),
      webPreferences: {
        preload: preloadFile(),
        contextIsolation: true,
        nodeIntegration: false,
        spellcheck: true,
        sandbox: false,
      },
    });
    require("./compose-editing-menu").installComposeEditingMenu(win, { Menu, htmlFile: opts.htmlFile });
    const contents = win.webContents;
    if (process.platform === "darwin") {
      // The native app Hide command uses Cmd+H. Leave its menu item and
      // every other window untouched; pass only this chord to Compose.
      contents.on("before-input-event", (_event, input) => {
        contents.setIgnoreMenuShortcuts(input.type === "keyDown" && input.meta
          && !input.control && !input.alt && !input.shift && String(input.key).toLowerCase() === "h");
      });
    }
    const id = contents.id;
    const record = { win, seed: clean, allowClose: false, closeRequested: false };
    records.set(id, record);
    win.webContents.setWindowOpenHandler(({ url }) => {
      let parsed;
      try { parsed = new URL(url); } catch { return { action: "deny" }; }
      if (parsed.protocol === "http:" || parsed.protocol === "https:" || parsed.protocol === "mailto:") {
        shell.openExternal(url).catch(() => {});
      }
      return { action: "deny" };
    });
    const clearResumedDraftOwner = () => { resumedDraftOwners.delete(contents); };
    const fail = () => {
      clearResumedDraftOwner();
      if (win.isDestroyed()) return;
      record.allowClose = true;
      win.close();
    };
    contents.once("destroyed", clearResumedDraftOwner);
    const disposeReviews = () => {
      opts.selectionTranslation?.dispose(contents);
      attachmentPromises?.dispose(contents);
    };
    contents.once("destroyed", disposeReviews);
    contents.on("did-start-navigation", (_event, _url, _sameDocument, mainFrame) => {
      if (mainFrame !== false) disposeReviews();
    });
    win.on("closed", () => {
      clearResumedDraftOwner();
      records.delete(id);
    });
    win.on("close", (event) => {
      const current = records.get(id);
      if (!current || current.allowClose) return;
      event.preventDefault();
      current.closeRequested = true;
      if (win.webContents.isLoading()) return;
      if (!win.isVisible()) win.show();
      win.focus();
      try { win.webContents.send("compose:requestClose"); } catch { /* the page is already gone */ }
    });
    win.webContents.on("did-finish-load", () => {
      if (win.isDestroyed()) return;
      win.setTitle(composeWindowTitle(record.seed));
      if (!record.closeRequested) return;
      try { win.webContents.send("compose:requestClose"); } catch { /* listener arrives with the page */ }
    });
    win.webContents.on("did-fail-load", (_event, _code, _desc, _url, isMainFrame) => {
      if (isMainFrame === false) return;
      fail();
    });
    // The window stays scoped to this draft. Reviews validate the current saved revision.
    if (owner) resumedDraftOwners.set(contents, { win, owner: Object.freeze(owner) });
    try {
      const loading = mode() === "asar"
        ? win.loadURL("morrow://local/index.html?role=compose")
        : win.loadFile(opts.htmlFile, { query: { role: "compose" } });
      loading.catch(fail);
    } catch (error) {
      clearResumedDraftOwner();
      throw error;
    }
    return { ok: true, id };
  }

  function open(seed, opener) {
    return openWindow(seed, opener);
  }

  function register() {
    ipcMain.handle("compose:open", (event, seed) => {
      const sender = event?.sender;
      const opener = sender && !sender.isDestroyed?.() ? BrowserWindow.fromWebContents(sender) : null;
      const shellWindow = typeof opts.getParent === "function" ? opts.getParent() : null;
      const frame = event?.senderFrame;
      const fromShell = shellWindow && opener === shellWindow && !shellWindow.isDestroyed()
        && sender === shellWindow.webContents && frame && frame === sender.mainFrame;
      return openWindow(seed, opener, fromShell);
    });
    ipcMain.handle("compose:pullSeed", (event) => {
      const record = records.get(event.sender.id);
      if (!record) return null;
      return JSON.parse(JSON.stringify(record.seed));
    });
    ipcMain.handle(TRANSLATE_SELECTION, (event, params) => {
      const sender = event.sender, frame = event.senderFrame, record = records.get(sender.id);
      const ownsFrame = () => record?.win.webContents === sender && !record.win.isDestroyed()
        && frame && frame === sender.mainFrame && !frame.detached && frame.url === sender.getURL()
        && require("./compose-editing-menu").composePage(frame.url, opts.htmlFile);
      // The existing preload exposes this Compose-only IPC transport. The
      // attachment action has its own review, callback and fixed instructions.
      if (params && Object.hasOwn(params, "attachmentPromise")) {
        if (!ownsFrame()) return { ok: false, message: "Open Preview Send in a Compose window to check attachments." };
        return getAttachmentPromises().answer(sender, params.attachmentPromise, async token => {
          if (!ownsFrame()) return false;
          const current = await frame.executeJavaScript(`composePreviewAttachmentPromiseCurrent(${JSON.stringify(token)}) === true`);
          return current === true && ownsFrame();
        });
      }
      if (!opts.selectionTranslation || !ownsFrame()) return { ok: false, message: "Open a first-party Compose window to translate a selection." };
      return opts.selectionTranslation.answer(sender, params, async (token, phase) => {
        if (!ownsFrame()) return false;
        const current = await frame.executeJavaScript(`window.morrowComposeTranslation?.current(${JSON.stringify(token)}, ${JSON.stringify(phase)}) === true`);
        return current === true && ownsFrame();
      });
    });
    ipcMain.handle("compose:setTitle", (event, text) => {
      const record = records.get(event.sender.id);
      if (!record || record.win.isDestroyed()) return false;
      record.win.setTitle(composeWindowTitle({ title: typeof text === "string" ? text : "" }));
      return true;
    });
    ipcMain.on("compose:allowClose", (event) => {
      const record = records.get(event.sender.id);
      if (!record || record.win.isDestroyed()) return;
      record.allowClose = true;
      record.win.close();
    });
    return { open, records };
  }

  return { open, register, records };
}

module.exports = {
  CHANNELS,
  MAX_SEED_CHARS,
  composeWindowTitle,
  sanitizeComposeSeed,
  composeWindowBounds,
  createComposeHost,
  getResumedDraftOwner,
};
