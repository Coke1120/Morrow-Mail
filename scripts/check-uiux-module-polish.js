"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const ROOT = path.resolve(__dirname, "..");

function makeEvent(type, extra = {}) {
  return {
    type,
    defaultPrevented: false,
    propagationStopped: false,
    preventDefault() {
      this.defaultPrevented = true;
    },
    stopPropagation() {
      this.propagationStopped = true;
    },
    ...extra,
  };
}

class FakeClassList {
  constructor() {
    this._set = new Set();
  }
  add(...names) {
    for (const n of names) if (n) this._set.add(n);
  }
  remove(...names) {
    for (const n of names) this._set.delete(n);
  }
  contains(name) {
    return this._set.has(name);
  }
  toggle(name, force) {
    if (force === undefined) {
      if (this._set.has(name)) {
        this._set.delete(name);
        return false;
      }
      this._set.add(name);
      return true;
    }
    if (force) this._set.add(name);
    else this._set.delete(name);
    return Boolean(force);
  }
}

class FakeElement {
  constructor(tagName, ownerDoc) {
    this.tagName = String(tagName || "DIV").toUpperCase();
    this.ownerDocument = ownerDoc;
    this.id = "";
    this._className = "";
    this.classList = new FakeClassList();
    this.textContent = "";
    this.hidden = false;
    this.disabled = false;
    this.open = false;
    this.type = "";
    this.value = "";
    this.checked = false;
    this.tabIndex = 0;
    this.dataset = {};
    this.style = {
      _map: new Map(),
      setProperty(k, v) {
        this._map.set(k, v);
        this[k] = v;
      },
      removeProperty(k) {
        this._map.delete(k);
        delete this[k];
      },
    };
    this.attributes = new Map();
    this.children = [];
    this.parentNode = null;
    this.listeners = new Map();
    this.isConnected = true;
    this._popoverOpen = false;
    this.clientWidth = 600;
    this.clientHeight = 400;
    this.scrollWidth = 500;
    this.scrollHeight = 300;
    this.scrollLeft = 0;
    this.scrollTop = 0;
    this.offsetWidth = 180;
    this.offsetHeight = 120;
    this.offsetTop = 0;
    this.naturalWidth = 0;
    this.naturalHeight = 0;
    this._rect = { left: 100, top: 40, right: 180, bottom: 70, width: 80, height: 30 };
    this._rects = [this._rect];
  }
  get className() {
    return this._className;
  }
  set className(val) {
    this._className = String(val || "");
    this.classList = new FakeClassList();
    for (const part of this._className.split(/\s+/).filter(Boolean)) this.classList.add(part);
  }
  get parentElement() {
    return this.parentNode;
  }
  setAttribute(name, value) {
    this.attributes.set(String(name), String(value));
    if (name === "id") this.id = String(value);
  }
  getAttribute(name) {
    return this.attributes.has(String(name)) ? this.attributes.get(String(name)) : null;
  }
  removeAttribute(name) {
    this.attributes.delete(String(name));
  }
  appendChild(child) {
    if (child && typeof child === "object") {
      if (child.parentNode && child.parentNode !== this) child.remove();
      child.parentNode = this;
      this.children.push(child);
    }
    return child;
  }
  append(...nodes) {
    for (const node of nodes) this.appendChild(node);
  }
  prepend(...nodes) {
    for (let i = nodes.length - 1; i >= 0; i--) {
      const child = nodes[i];
      if (child && typeof child === "object") {
        if (child.parentNode && child.parentNode !== this) child.remove();
        child.parentNode = this;
        this.children.unshift(child);
      }
    }
  }
  insertBefore(child, ref) {
    if (child.parentNode) child.remove();
    child.parentNode = this;
    const idx = this.children.indexOf(ref);
    if (idx === -1) this.children.push(child);
    else this.children.splice(idx, 0, child);
    return child;
  }
  before(...nodes) {
    if (!this.parentNode) return;
    for (const node of nodes) this.parentNode.insertBefore(node, this);
  }
  after(...nodes) {
    if (!this.parentNode) return;
    const idx = this.parentNode.children.indexOf(this);
    let pos = idx + 1;
    for (const node of nodes) {
      if (node.parentNode) node.remove();
      node.parentNode = this.parentNode;
      this.parentNode.children.splice(pos++, 0, node);
    }
  }
  remove() {
    if (this.parentNode) {
      const idx = this.parentNode.children.indexOf(this);
      if (idx !== -1) this.parentNode.children.splice(idx, 1);
      this.parentNode = null;
    }
  }
  replaceChildren(...nodes) {
    for (const c of this.children) c.parentNode = null;
    this.children = [];
    this.append(...nodes);
  }
  contains(node) {
    let cur = node;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parentNode;
    }
    return false;
  }
  matches(selector) {
    for (const part of String(selector).split(",").map(s => s.trim())) {
      if (part === ":popover-open" && this._popoverOpen) return true;
      if (part === ".compact-menu:popover-open" && this.classList.contains("compact-menu") && this._popoverOpen) return true;
      if (part === "[hidden]" && this.hidden) return true;
      if (part.startsWith("#") && this.id === part.slice(1)) return true;
      if (part.startsWith(".") && this.classList.contains(part.slice(1))) return true;
      if (part.toUpperCase() === this.tagName) return true;
      const attrMatch = /^\[data-action="([^"]+)"\]$/.exec(part);
      if (attrMatch && this.dataset.action === attrMatch[1]) return true;
      const simpleAttr = /^\[([a-z-]+)\]$/.exec(part);
      if (simpleAttr && this.attributes.has(simpleAttr[1])) return true;
      if (part === "button:not(:disabled)" && this.tagName === "BUTTON" && !this.disabled) return true;
    }
    return false;
  }
  closest(selector) {
    let cur = this;
    while (cur) {
      if (cur.matches(selector)) return cur;
      cur = cur.parentNode;
    }
    return null;
  }
  querySelectorAll(selector) {
    if (selector.startsWith(":scope > ")) {
      const sub = selector.slice(":scope > ".length);
      return this.children.filter(c => c.matches(sub));
    }
    const out = [];
    const walk = node => {
      for (const child of node.children) {
        if (child.matches(selector)) out.push(child);
        walk(child);
      }
    };
    walk(this);
    return out;
  }
  querySelector(selector) {
    return this.querySelectorAll(selector)[0] || null;
  }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  removeEventListener(type, fn) {
    const list = this.listeners.get(type);
    if (!list) return;
    const idx = list.indexOf(fn);
    if (idx !== -1) list.splice(idx, 1);
  }
  dispatchEvent(event) {
    const list = [...(this.listeners.get(event.type) || [])];
    for (const fn of list) fn(event);
    return !event.defaultPrevented;
  }
  click() {
    if (this.disabled) return;
    const targetId = this.getAttribute("popovertarget");
    if (targetId) {
      const target = this.ownerDocument.getElementById(targetId);
      if (target) {
        if (target._popoverOpen) target.hidePopover();
        else target.showPopover();
      }
    }
    this.dispatchEvent(makeEvent("click", { target: this }));
  }
  showPopover() {
    if (this._popoverOpen) return;
    this._popoverOpen = true;
    this.dispatchEvent(makeEvent("toggle", { target: this }));
  }
  hidePopover() {
    if (!this._popoverOpen) return;
    this._popoverOpen = false;
    this.dispatchEvent(makeEvent("toggle", { target: this }));
  }
  focus() {
    this.ownerDocument.activeElement = this;
  }
  showModal() {
    this.open = true;
  }
  close() {
    this.open = false;
    this.dispatchEvent(makeEvent("close", { target: this }));
  }
  getBoundingClientRect() {
    return { ...this._rect };
  }
  getClientRects() {
    return this._rects;
  }
  getContext() {
    return { clearRect() {}, fillRect() {}, save() {}, restore() {} };
  }
  hasPointerCapture() {
    return false;
  }
  releasePointerCapture() {}
  setPointerCapture() {}
}

function createFakeDocument() {
  const doc = {
    activeElement: null,
    documentElement: null,
    body: null,
    _listeners: new Map(),
    createElement(tag) {
      return new FakeElement(tag, doc);
    },
    createElementNS(_ns, tag) {
      return new FakeElement(tag, doc);
    },
    createTextNode(text) {
      return { nodeType: 3, data: String(text), textContent: String(text), remove() {} };
    },
    getElementById(id) {
      const walk = node => {
        if (node.id === id) return node;
        for (const c of node.children) {
          const hit = walk(c);
          if (hit) return hit;
        }
        return null;
      };
      return walk(doc.body);
    },
    querySelector(sel) {
      return doc.body.querySelector(sel);
    },
    querySelectorAll(sel) {
      return doc.body.querySelectorAll(sel);
    },
    addEventListener(type, fn) {
      if (!doc._listeners.has(type)) doc._listeners.set(type, []);
      doc._listeners.get(type).push(fn);
    },
    dispatchEvent(event) {
      for (const fn of doc._listeners.get(event.type) || []) fn(event);
      return !event.defaultPrevented;
    },
  };
  doc.documentElement = new FakeElement("html", doc);
  doc.body = new FakeElement("body", doc);
  doc.documentElement.appendChild(doc.body);
  doc.activeElement = doc.body;
  return doc;
}

function createRafHarness() {
  let nextId = 1;
  const queue = new Map();
  let cancelled = 0;
  let scheduled = 0;
  return {
    requestAnimationFrame(cb) {
      const id = nextId++;
      scheduled++;
      queue.set(id, cb);
      return id;
    },
    cancelAnimationFrame(id) {
      if (queue.delete(id)) cancelled++;
    },
    flush() {
      const entries = [...queue.entries()];
      queue.clear();
      for (const [, cb] of entries) cb();
    },
    get pending() {
      return queue.size;
    },
    get scheduled() {
      return scheduled;
    },
    get cancelled() {
      return cancelled;
    },
  };
}

test("compact-mail: ResizeObserver rAF batching, width dedup, cancel on unmount, and popover focusout/resize", () => {
  const doc = createFakeDocument();
  const raf = createRafHarness();
  const winListeners = new Map();
  const observers = [];

  class MockResizeObserver {
    constructor(cb) {
      this.cb = cb;
      this.disconnected = false;
      observers.push(this);
    }
    observe() {}
    disconnect() {
      this.disconnected = true;
    }
    trigger() {
      this.cb();
    }
  }

  function FakeHTMLElement() {}
  FakeHTMLElement.prototype.showPopover = FakeElement.prototype.showPopover;
  FakeHTMLElement.prototype.hidePopover = FakeElement.prototype.hidePopover;

  const ctx = vm.createContext({
    document: doc,
    HTMLElement: FakeHTMLElement,
    ResizeObserver: MockResizeObserver,
    requestAnimationFrame: raf.requestAnimationFrame,
    cancelAnimationFrame: raf.cancelAnimationFrame,
    innerWidth: 1000,
    innerHeight: 800,
    window: null,
  });
  ctx.window = ctx;
  ctx.addEventListener = (type, fn) => {
    if (!winListeners.has(type)) winListeners.set(type, []);
    winListeners.get(type).push(fn);
  };
  ctx.dispatchWindowEvent = event => {
    for (const fn of winListeners.get(event.type) || []) fn(event);
  };

  const src = fs.readFileSync(path.join(ROOT, "renderer/compact-mail.js"), "utf8");
  vm.runInContext(src, ctx, { filename: "compact-mail.js" });

  // Build reader pane
  const pane = doc.createElement("div");
  const bar = doc.createElement("div");
  bar.className = "reader-actions";
  bar.clientWidth = 600;
  bar.scrollWidth = 500;
  for (const action of ["reply", "forward", "archive", "move", "trash"]) {
    const btn = doc.createElement("button");
    btn.dataset.action = action;
    bar.appendChild(btn);
  }
  pane.appendChild(bar);
  doc.body.appendChild(pane);

  ctx.morrowCompactMail.mountReader(pane);
  assert.equal(observers.length, 1);

  // Same-width trigger should not schedule rAF
  observers[0].trigger();
  assert.equal(raf.scheduled, 0, "same clientWidth must not schedule layout rAF");

  // Multiple width changes in same frame coalesce into 1 rAF
  bar.clientWidth = 400;
  observers[0].trigger();
  bar.clientWidth = 350;
  observers[0].trigger();
  assert.equal(raf.scheduled, 1, "multiple resizes in one frame must coalesce into 1 rAF");
  raf.flush();
  assert.equal(raf.pending, 0);

  // Pending rAF is cancelled when bar disconnects
  bar.clientWidth = 620;
  observers[0].trigger();
  assert.equal(raf.pending, 1);
  bar.isConnected = false;
  observers[0].trigger();
  assert.equal(raf.cancelled, 1, "disconnecting bar must cancel pending layout rAF");
  assert.equal(observers[0].disconnected, true);

  // Re-mount on a fresh pane to test popover focusout & window resize
  pane.remove();
  const pane2 = doc.createElement("div");
  const bar2 = doc.createElement("div");
  bar2.className = "reader-actions";
  bar2.clientWidth = 600;
  bar2.scrollWidth = 500;
  const reply2 = doc.createElement("button");
  reply2.dataset.action = "reply";
  bar2.appendChild(reply2);
  pane2.appendChild(bar2);
  doc.body.appendChild(pane2);

  ctx.morrowCompactMail.mountReader(pane2);
  const moreTrigger = doc.getElementById("compact-reader-more-open");
  const morePopup = doc.getElementById("compact-reader-more");
  const outsideBtn = doc.createElement("button");
  doc.body.appendChild(outsideBtn);

  // Open popover
  moreTrigger.click();
  assert.equal(morePopup._popoverOpen, true);

  // focusout with null relatedTarget (non-focusable click inside popup) stays open
  morePopup.dispatchEvent(makeEvent("focusout", { relatedTarget: null }));
  assert.equal(morePopup._popoverOpen, true, "null relatedTarget must not prematurely close popover");

  // focusout to an element outside popup and trigger closes popover
  morePopup.dispatchEvent(makeEvent("focusout", { relatedTarget: outsideBtn }));
  assert.equal(morePopup._popoverOpen, false, "focusout to outside element must close popover");

  // Re-open popover and test window resize repositioning + closing when trigger hidden
  moreTrigger._rect = { left: 120, top: 50, right: 200, bottom: 80, width: 80, height: 30 };
  moreTrigger.click();
  assert.equal(morePopup._popoverOpen, true);
  assert.equal(morePopup.style.left, "120px");

  moreTrigger._rect = { left: 260, top: 50, right: 340, bottom: 80, width: 80, height: 30 };
  ctx.dispatchWindowEvent(makeEvent("resize"));
  raf.flush();
  assert.equal(morePopup.style.left, "260px", "window resize must reposition open popover");

  // If trigger becomes hidden (0 client rects), window resize closes the popover
  moreTrigger._rects = [];
  ctx.dispatchWindowEvent(makeEvent("resize"));
  raf.flush();
  assert.equal(morePopup._popoverOpen, false, "window resize must close popover if trigger is hidden");
});

test("pdf-preview: toolbar Escape routes through #attachment-preview-close or cancel event, and bundle is in sync", async () => {
  const rawPdf = fs.readFileSync(path.join(ROOT, "renderer/pdf-preview.js"), "utf8");
  const bundlePdf = fs.readFileSync(path.join(ROOT, "renderer/pdf-preview.bundle.js"), "utf8");
  assert.match(bundlePdf, /#attachment-preview-close/, "pdf-preview.bundle.js must be rebuilt with #attachment-preview-close Escape routing");

  const stripped = rawPdf.replace(/^import[^\r\n]*\r?\n/gm, "");
  const doc = createFakeDocument();
  const raf = createRafHarness();

  class FakeEventCtor {
    constructor(type, opts = {}) {
      this.type = type;
      this.bubbles = Boolean(opts.bubbles);
      this.cancelable = Boolean(opts.cancelable);
      this.defaultPrevented = false;
    }
    preventDefault() {
      this.defaultPrevented = true;
    }
  }

  class MockObserver {
    observe() {}
    disconnect() {}
  }

  const fakePage = {
    rotate: 0,
    getViewport({ scale = 1 }) {
      return { width: 595 * scale, height: 842 * scale };
    },
    render() {
      return { promise: Promise.resolve(), cancel() {} };
    },
    getTextContent() {
      return Promise.resolve({ items: [{ str: "Hello", hasEOL: true }] });
    },
    cleanup() {},
  };

  const ctx = vm.createContext({
    document: doc,
    window: null,
    globalThis: null,
    Event: FakeEventCtor,
    URL,
    Uint8Array,
    Promise,
    Map,
    WeakMap,
    Set,
    setTimeout,
    clearTimeout,
    requestAnimationFrame: raf.requestAnimationFrame,
    cancelAnimationFrame: raf.cancelAnimationFrame,
    IntersectionObserver: MockObserver,
    ResizeObserver: MockObserver,
    getComputedStyle: () => ({ paddingLeft: "0", paddingRight: "0" }),
    PDFWorker: class {},
    getDocument: () => ({
      promise: Promise.resolve({
        numPages: 1,
        getPage: () => Promise.resolve(fakePage),
      }),
      destroy: () => Promise.resolve(),
    }),
    WorkerMessageHandler: {},
    devicePixelRatio: 1,
    location: { href: "file:///index.html" },
  });
  ctx.window = ctx;
  ctx.globalThis = ctx;

  vm.runInContext(stripped, ctx, { filename: "pdf-preview.js" });

  // Case 1: Dialog with #attachment-preview-close button
  const dialog1 = doc.createElement("dialog");
  dialog1.open = true;
  const closeBtn = doc.createElement("button");
  closeBtn.id = "attachment-preview-close";
  let closeBtnClicks = 0;
  let directCloseCalls = 0;
  closeBtn.addEventListener("click", () => { closeBtnClicks++; });
  dialog1.close = () => { directCloseCalls++; dialog1.open = false; };
  const stage1 = doc.createElement("div");
  const pages1 = doc.createElement("div");
  pages1.clientWidth = 600;
  stage1.appendChild(pages1);
  dialog1.append(closeBtn, stage1);
  doc.body.appendChild(dialog1);

  const ac1 = new AbortController();
  await ctx.morrowPdf.render({ pages: pages1, stage: stage1, data: new Uint8Array([1]), signal: ac1.signal });
  const toolbar1 = dialog1.querySelector(".pdf-preview-controls");
  assert.ok(toolbar1, "PDF preview toolbar should mount");
  const esc1 = makeEvent("keydown", { key: "Escape", isComposing: false });
  toolbar1.dispatchEvent(esc1);
  assert.equal(esc1.defaultPrevented, true);
  assert.equal(closeBtnClicks, 1, "Escape in PDF toolbar must click #attachment-preview-close when present");
  assert.equal(directCloseCalls, 0, "must not bypass #attachment-preview-close with direct dialog.close()");
  ac1.abort();

  // Case 2: Dialog without #attachment-preview-close dispatches cancelable cancel event
  const dialog2 = doc.createElement("dialog");
  dialog2.open = true;
  let cancelEvents = 0;
  let dialog2Closes = 0;
  dialog2.addEventListener("cancel", ev => {
    cancelEvents++;
    ev.preventDefault();
  });
  dialog2.close = () => { dialog2Closes++; dialog2.open = false; };
  const stage2 = doc.createElement("div");
  const pages2 = doc.createElement("div");
  pages2.clientWidth = 600;
  stage2.appendChild(pages2);
  dialog2.append(stage2);
  doc.body.appendChild(dialog2);

  const ac2 = new AbortController();
  await ctx.morrowPdf.render({ pages: pages2, stage: stage2, data: new Uint8Array([1]), signal: ac2.signal });
  const toolbar2 = dialog2.querySelector(".pdf-preview-controls");
  toolbar2.dispatchEvent(makeEvent("keydown", { key: "Escape", isComposing: false }));
  assert.equal(cancelEvents, 1, "Escape must dispatch cancel event on dialog");
  assert.equal(dialog2Closes, 0, "preventDefault() on cancel event must stop direct dialog.close()");
  ac2.abort();
});

test("image-preview: ResizeObserver rAF batching and cancelAnimationFrame cleanup on clear", () => {
  const doc = createFakeDocument();
  const raf = createRafHarness();
  const observers = [];

  class MockResizeObserver {
    constructor(cb) {
      this.cb = cb;
      observers.push(this);
    }
    observe() {}
    disconnect() {}
    trigger() {
      this.cb();
    }
  }

  const ctx = vm.createContext({
    document: doc,
    window: null,
    ResizeObserver: MockResizeObserver,
    requestAnimationFrame: raf.requestAnimationFrame,
    cancelAnimationFrame: raf.cancelAnimationFrame,
    devicePixelRatio: 1,
  });
  ctx.window = ctx;

  const src = fs.readFileSync(path.join(ROOT, "renderer/image-preview.js"), "utf8");
  vm.runInContext(src, ctx, { filename: "image-preview.js" });

  const dialog = doc.createElement("dialog");
  dialog.open = true;
  const controls = doc.createElement("div");
  controls.className = "image-preview-controls";
  const stage = doc.createElement("div");
  stage.id = "attachment-preview-stage";
  stage.clientWidth = 800;
  stage.clientHeight = 600;
  const img = doc.createElement("img");
  img.id = "attachment-preview-image";
  img.naturalWidth = 1600;
  img.naturalHeight = 1200;
  const mkAttr = attr => {
    const el = doc.createElement("button");
    el.setAttribute(attr, "");
    return el;
  };
  dialog.append(
    controls,
    stage,
    img,
    mkAttr("data-image-previous"),
    mkAttr("data-image-next"),
    mkAttr("data-image-count"),
    mkAttr("data-image-zoom"),
    mkAttr("data-image-zoom-in"),
    mkAttr("data-image-zoom-out"),
    mkAttr("data-image-actual"),
    mkAttr("data-image-fit"),
  );
  doc.body.appendChild(dialog);

  const preview = ctx.morrowImagePreview.create(dialog, () => "image", () => {});
  const email = { accountId: "a1", id: "m1", folderId: "INBOX", bodyEpoch: 1, attachments: [{ id: "att1", filename: "a.png" }] };
  const token = preview.show(email, email.attachments[0], () => email);
  preview.ready(token);

  // Trigger resize 3 times in one frame -> only 1 rAF scheduled
  stage.clientWidth = 400;
  observers[0].trigger();
  stage.clientWidth = 300;
  observers[0].trigger();
  stage.clientWidth = 200;
  observers[0].trigger();
  assert.equal(raf.scheduled, 1, "multiple ResizeObserver callbacks must coalesce into 1 rAF");
  raf.flush();
  assert.equal(img.style.width, "176px", "flushed rAF must size image to latest stage width (200 - 24)");

  // Trigger resize then clear() -> pending rAF must be cancelled
  stage.clientWidth = 500;
  observers[0].trigger();
  assert.equal(raf.pending, 1);
  preview.clear();
  assert.equal(raf.cancelled, 1, "clear() must cancel pending image resize rAF");
});

test("sent-followup: openOriginal moves focus into subpage and Escape returns to list with restored focus", async () => {
  const doc = createFakeDocument();
  const ctx = vm.createContext({
    document: doc,
    window: null,
    Option: function Option(text, value) {
      const opt = doc.createElement("option");
      opt.textContent = text;
      opt.value = value;
      return opt;
    },
    setTimeout,
    clearTimeout,
    encodeURIComponent,
    Date,
  });
  ctx.window = ctx;
  ctx.addEventListener = () => {};

  const src = fs.readFileSync(path.join(ROOT, "renderer/sent-followup.js"), "utf8");
  vm.runInContext(src, ctx, { filename: "sent-followup.js" });

  const row = {
    accountId: "acc1",
    messageId: "msg1",
    emailId: "e1",
    subject: "Follow-up subject",
    mailbox: "work@example.com",
    recipient: "bob@example.com",
    state: "due",
    dueAt: Date.now() - 1000,
    canOpen: true,
  };

  const api = ctx.morrowSentFollowups.create({
    call: async (_channel, payload) => {
      if (payload.action === "list") return { sent: [row], personal: [] };
      if (payload.action === "overview") {
        return {
          sent: [row],
          personal: [],
          history: [],
          accounts: [{ id: "acc1", label: "work@example.com" }],
          settings: { proactiveEnabled: false },
          semanticStatus: null,
        };
      }
      if (payload.action === "open") {
        return { email: { subject: "Follow-up subject", from: "me@example.com", to: ["bob@example.com"] } };
      }
      return {};
    },
    paintOriginal(container) {
      container.append(doc.createElement("p"));
    },
  });

  const host = doc.createElement("div");
  doc.body.appendChild(host);
  api.installList(host);
  await new Promise(r => setTimeout(r, 10));

  // Open list dialog
  const shortcutBtn = host.children[0];
  shortcutBtn.click();
  await new Promise(r => setTimeout(r, 10));

  const dialog = doc.getElementById("sent-followups-dialog");
  assert.equal(dialog.open, true);

  const openerKey = encodeURIComponent(JSON.stringify([row.accountId, row.messageId]));
  const openerBtn = doc.getElementById(`sent-followup-${openerKey}-0`);
  assert.ok(openerBtn, "opener button must exist in follow-ups list");
  openerBtn.focus();
  assert.equal(doc.activeElement, openerBtn);

  // Open original subpage
  openerBtn.click();
  await new Promise(r => setTimeout(r, 10));

  const backBtn = doc.getElementById("sent-followups-back");
  assert.ok(backBtn, "back button must exist on original subpage");
  assert.equal(doc.activeElement, backBtn, "openOriginal must move focus to Back button instead of dropping to body");

  // First Escape (cancel event) returns to list and restores focus to opener
  const cancel1 = makeEvent("cancel");
  dialog.dispatchEvent(cancel1);
  assert.equal(cancel1.defaultPrevented, true);
  assert.equal(dialog.open, true, "Escape on original subpage must keep dialog open and return to list");
  const restoredOpener = doc.getElementById(`sent-followup-${openerKey}-0`);
  assert.equal(doc.activeElement, restoredOpener, "returning to list via Escape must restore focus to opener button");

  // Second Escape on list closes dialog
  const cancel2 = makeEvent("cancel");
  dialog.dispatchEvent(cancel2);
  assert.equal(dialog.open, false, "Escape on list subpage must close dialog");
});

test("timeline: Escape closes #timeline-source first and restores focus to trigger before closing dialog", async () => {
  const doc = createFakeDocument();
  const ids = [
    "timeline-dialog", "timeline-mode", "timeline-busy", "timeline-result", "timeline-status",
    "timeline-keywords", "timeline-contacts", "timeline-partial", "timeline-format",
    "timeline-export-confirm", "timeline-case-title", "timeline-search", "timeline-search-button",
    "timeline-review-case", "timeline-case", "timeline-case-confirm", "timeline-generate",
    "timeline-cancel", "timeline-export", "timeline-delete", "timeline-saved", "timeline-close",
    "timeline-form", "timeline-thread-scope", "timeline-case-scope", "timeline-preview",
    "timeline-processing", "timeline-processing-counts", "timeline-processing-sources",
    "timeline-partial-choice", "timeline-source", "timeline-source-content", "timeline-source-close",
    "timeline-selection", "timeline-candidates", "timeline-search-status", "timeline-history",
    "timeline-description", "timeline-exports",
  ];
  const dialog = doc.createElement("dialog");
  dialog.id = "timeline-dialog";
  doc.body.appendChild(dialog);
  for (const id of ids) {
    if (id === "timeline-dialog") continue;
    const el = doc.createElement(id.includes("button") || id.endsWith("close") || id.endsWith("cancel") || id.endsWith("export") || id.endsWith("delete") || id.endsWith("generate") ? "button" : "div");
    el.id = id;
    if (id === "timeline-mode") el.value = "case";
    if (id === "timeline-source") el.hidden = true;
    dialog.appendChild(el);
  }

  const ctx = vm.createContext({
    document: doc,
    window: null,
    navigator: { language: "en" },
    Intl,
    Date,
    Map,
    Set,
    setTimeout,
    clearTimeout,
  });
  ctx.window = ctx;

  const src = fs.readFileSync(path.join(ROOT, "renderer/timeline.js"), "utf8");
  vm.runInContext(src, ctx, { filename: "timeline.js" });

  const tl = ctx.morrowTimeline.mount({
    api: {
      on() {},
      invoke: async channel => {
        if (channel === "timeline:prepare") {
          return {
            success: true,
            data: {
              manifestToken: "tok-1",
              accounts: ["me@example.com"],
              threads: 1,
              provider: "test",
              destination: "local",
              model: "m1",
              allowed: true,
              chunks: 1,
              estimatedInputBytes: 100,
              limits: { sourceBytes: 10000, inputBytes: 10000, calls: 5, outputTokens: 1000, jobMs: 60000 },
              coverage: { included_message_count: 1, selected_message_count: 1, omitted_message_count: 0 },
              messages: [{ accountId: "a1", messageId: "m1", subject: "Alpha", from: "a@b.com", date: "2026-01-01", dateSource: "header", complete: true }],
            },
          };
        }
        if (channel === "timeline:check") return { success: true, data: {} };
        if (channel === "timeline:list") return { success: true, data: [] };
        if (channel === "timeline:source") {
          return { success: true, data: { subject: "Alpha", from: "a@b.com", to: [], cc: [], date: "2026-01-01", dateSource: "header", complete: true, text: "Body" } };
        }
        return { success: true, data: {} };
      },
    },
    document: doc,
  });

  await tl.open({ id: "m1", accountId: "a1", subject: "Alpha", from: "a@b.com" });
  // Switch to case mode so selection rows with "Read cached source" buttons render
  doc.getElementById("timeline-mode").value = "case";
  doc.getElementById("timeline-mode").dispatchEvent(makeEvent("change"));
  await new Promise(r => setTimeout(r, 10));

  const sourceBtn = doc.getElementById("timeline-selection").querySelector(".timeline-source-button");
  assert.ok(sourceBtn, "Read cached source button should exist in selection");
  sourceBtn.click();
  await new Promise(r => setTimeout(r, 10));

  const sourcePanel = doc.getElementById("timeline-source");
  assert.equal(sourcePanel.hidden, false, "#timeline-source should be visible");
  assert.equal(doc.activeElement, sourcePanel, "focus should move to #timeline-source");

  // First Escape closes only #timeline-source and restores focus to sourceBtn
  const cancel1 = makeEvent("cancel");
  dialog.dispatchEvent(cancel1);
  assert.equal(cancel1.defaultPrevented, true);
  assert.equal(sourcePanel.hidden, true, "first Escape must hide #timeline-source");
  assert.equal(dialog.open, true, "first Escape must keep #timeline-dialog open");
  assert.equal(doc.activeElement, sourceBtn, "first Escape must restore focus to Read cached source trigger");

  // Second Escape closes #timeline-dialog
  const cancel2 = makeEvent("cancel");
  dialog.dispatchEvent(cancel2);
  assert.equal(dialog.open, false, "second Escape must close #timeline-dialog");
});

test("compose-attachments, setup-guide dark tokens, and compose-draft-versions narrow CSS guards", () => {
  const appCss = fs.readFileSync(path.join(ROOT, "renderer/app.css"), "utf8").replace(/\r\n/g, "\n");
  const draftToolsCss = fs.readFileSync(path.join(ROOT, "renderer/compose-draft-tools.css"), "utf8").replace(/\r\n/g, "\n");

  const extractRule = (css, re, label) => {
    const m = css.match(re);
    assert.ok(m, `Missing CSS rule for ${label}`);
    return m[1];
  };

  // P1: .compose-attachments must shrink/wrap without clipping Preview/Remove
  const filesRule = extractRule(appCss, /\.compose-files\s*\{([^}]*)\}/, ".compose-files");
  const listRule = extractRule(appCss, /\.compose-attachments\s*\{([^}]*)\}/, ".compose-attachments");
  const itemRule = extractRule(appCss, /\.compose-attachments\s+li\s*\{([^}]*)\}/, ".compose-attachments li");
  const nameRule = extractRule(appCss, /\.compose-attachments\s+\.name\s*\{([^}]*)\}/, ".compose-attachments .name");
  const sizeRule = extractRule(appCss, /\.compose-attachments\s+\.size\s*\{([^}]*)\}/, ".compose-attachments .size");
  const btnRule = extractRule(appCss, /\.compose-attachments\s+button\s*\{([^}]*)\}/, ".compose-attachments button");

  assert.match(filesRule, /min-width\s*:\s*0\b/, ".compose-files must set min-width: 0");
  assert.match(listRule, /min-width\s*:\s*0\b/, ".compose-attachments must set min-width: 0");
  assert.match(listRule, /max-width\s*:\s*100%/, ".compose-attachments must set max-width: 100%");
  assert.match(itemRule, /min-width\s*:\s*0\b/, ".compose-attachments li must set min-width: 0");
  assert.match(itemRule, /max-width\s*:\s*100%/, ".compose-attachments li must set max-width: 100%");
  assert.match(itemRule, /box-sizing\s*:\s*border-box/, ".compose-attachments li must set box-sizing: border-box");
  assert.match(nameRule, /min-width\s*:\s*0\b/, ".compose-attachments .name must set min-width: 0");
  assert.match(nameRule, /flex\s*:\s*1\s+1\s+auto/, ".compose-attachments .name must set flex: 1 1 auto");
  assert.match(nameRule, /max-width\s*:\s*240px/, ".compose-attachments .name must cap max-width: 240px");
  assert.match(nameRule, /text-overflow\s*:\s*ellipsis/, ".compose-attachments .name must preserve ellipsis");
  assert.match(sizeRule, /flex\s*:\s*0\s+0\s+auto/, ".compose-attachments .size must set flex: 0 0 auto");
  assert.match(sizeRule, /white-space\s*:\s*nowrap/, ".compose-attachments .size must set white-space: nowrap");
  assert.match(btnRule, /flex\s*:\s*0\s+0\s+auto/, ".compose-attachments button must set flex: 0 0 auto");
  assert.match(btnRule, /white-space\s*:\s*nowrap/, ".compose-attachments button must set white-space: nowrap");
  assert.match(
    appCss,
    /@media\s*\(max-width:\s*480px\)\s*\{[\s\S]*?\.compose-attachments\s+li\s*\{[^}]*flex-wrap\s*:\s*wrap/,
    "Narrow viewports (<=480px) must allow .compose-attachments li to wrap cleanly"
  );

  // P2: #setup-guide dark accent-ink outline contrast & --line border tokens
  const currentStepRule = extractRule(
    appCss,
    /#setup-guide-steps\s+\[aria-current="step"\]\s*\{([^}]*)\}/,
    "#setup-guide-steps [aria-current=step]"
  );
  const guideCardRule = extractRule(appCss, /\.setup-guide-card\s*\{([^}]*)\}/, ".setup-guide-card");
  const guideSettingsRule = extractRule(appCss, /\.setup-guide-settings\s*\{([^}]*)\}/, ".setup-guide-settings");

  assert.match(currentStepRule, /outline\s*:\s*2px\s+solid\s+var\(--accent-ink\)/, "#setup-guide-steps [aria-current=step] must use var(--accent-ink)");
  assert.match(guideCardRule, /border\s*:\s*1px\s+solid\s+var\(--line\)/, ".setup-guide-card must use var(--line)");
  assert.match(guideSettingsRule, /border-bottom\s*:\s*1px\s+solid\s+var\(--line\)/, ".setup-guide-settings must use var(--line)");
  assert.doesNotMatch(appCss, /var\(--border\b/, "renderer/app.css must not reference undefined var(--border)");

  // Verify light and dark --accent-ink contrast against --paper >= 4.5:1
  const hexToRgb = hex => {
    const clean = hex.trim().replace(/^#/, "");
    const n = parseInt(clean, 16);
    return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
  };
  const lum = rgb => {
    const [r, g, b] = rgb.map(v => {
      const s = v / 255;
      return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const contrast = (a, b) => {
    const l1 = lum(a), l2 = lum(b);
    return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
  };
  const lightBlock = extractRule(appCss, /:root\s*\{([^}]*)\}/, ":root");
  const darkBlock = extractRule(appCss, /:root\[data-theme="dark"\]\s*\{([^}]*)\}/, ':root[data-theme="dark"]');
  const readHex = (block, name) => {
    const m = block.match(new RegExp(`${name}\\s*:\\s*(#[0-9a-fA-F]{6})`));
    assert.ok(m, `Missing hex token ${name}`);
    return hexToRgb(m[1]);
  };
  const lightAccentContrast = contrast(readHex(lightBlock, "--accent"), readHex(lightBlock, "--paper"));
  const darkAccentContrast = contrast(readHex(darkBlock, "--accent-ink"), readHex(darkBlock, "--paper"));
  assert.ok(lightAccentContrast >= 4.5, `Light --accent-ink contrast ${lightAccentContrast.toFixed(2)} < 4.5`);
  assert.ok(darkAccentContrast >= 4.5, `Dark --accent-ink contrast ${darkAccentContrast.toFixed(2)} < 4.5`);

  // P3: .compose-draft-versions keeps 2 columns on desktop and collapses to 1fr at <=420px
  const versionsRule = extractRule(draftToolsCss, /\.compose-draft-versions\s*\{([^}]*)\}/, ".compose-draft-versions");
  assert.match(versionsRule, /grid-template-columns\s*:\s*repeat\(2,\s*minmax\(0,\s*1fr\)\)/, "Desktop .compose-draft-versions must remain 2 columns");
  assert.match(
    draftToolsCss,
    /@media\s*\(max-width:\s*420px\)\s*\{[\s\S]*?\.compose-draft-versions\s*\{[^}]*grid-template-columns\s*:\s*1fr\b/,
    "Narrow viewport (<=420px) must collapse .compose-draft-versions to single column (1fr)"
  );
});
