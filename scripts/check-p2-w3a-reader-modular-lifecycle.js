// P2-W3-A: reader-controller.js & attachment-preview-controller.js extraction,
// manifest role contract (preserving translate role), fast Base64->Uint8Array decode,
// centralized Reader teardown (view switch, folder switch, account removal) with
// zero leaked Blob URLs / ResizeObservers / preview controllers, retry flow, and
// 100% preservation of check-script-extracted app.js function entrypoints.
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const ROOT = path.resolve(__dirname, "..");
const RENDERER_DIR = path.join(ROOT, "renderer");
const SCRIPTS_DIR = path.join(ROOT, "scripts");

const readerControllerModule = require("../renderer/reader-controller");
const attachmentPreviewModule = require("../renderer/attachment-preview-controller");
const windowScripts = require("../renderer/window-scripts");

function readNormalized(filePath) {
  return fs.readFileSync(filePath, "utf8").replace(/\r?\n/g, "\n");
}

function createRendererFixture(t, role = "main") {
  const html = readNormalized(path.join(RENDERER_DIR, "index.html"));
  const dom = new JSDOM(html, {
    url: `https://fixture.invalid/${role === "main" ? "" : `?role=${role}`}`,
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());

  const { window } = dom;
  const { document } = window;
  if (role !== "main") document.documentElement.dataset.window = role;

  const createdBlobUrls = [];
  const revokedBlobUrls = [];
  let blobSeq = 0;
  window.URL.createObjectURL = () => {
    blobSeq += 1;
    const url = `blob:fixture-preview-${blobSeq}`;
    createdBlobUrls.push(url);
    return url;
  };
  window.URL.revokeObjectURL = (url) => {
    revokedBlobUrls.push(url);
  };

  const roStats = { created: 0, observed: 0, disconnected: 0 };
  window.ResizeObserver = class MockResizeObserver {
    constructor(cb) {
      this.cb = cb;
      this.targets = new Set();
      roStats.created += 1;
    }
    observe(target) {
      this.targets.add(target);
      roStats.observed += 1;
    }
    disconnect() {
      this.targets.clear();
      roStats.disconnected += 1;
    }
  };
  window.IntersectionObserver = class {
    observe() {}
    disconnect() {}
  };
  window.requestAnimationFrame = (fn) => setTimeout(fn, 0);
  window.cancelAnimationFrame = (id) => clearTimeout(id);
  window.HTMLElement.prototype.scrollIntoView = () => {};
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => {
      dialog.open = true;
      dialog.setAttribute("open", "");
    };
    dialog.close = () => {
      if (!dialog.open) return;
      dialog.open = false;
      dialog.removeAttribute("open");
      dialog.dispatchEvent(new window.Event("close"));
    };
  }

  const invoked = [];
  let invokeHandler = async () => ({ success: true, data: null });
  window.morrow = {
    on() { return () => {}; },
    invoke: async (channel, payload) => {
      invoked.push({ channel, payload });
      return invokeHandler(channel, payload);
    },
  };

  const ctx = dom.getInternalVMContext();
  if (!window.crypto?.randomUUID) {
    Object.defineProperty(window, "crypto", {
      value: require("node:crypto").webcrypto,
      configurable: true,
    });
  }
  const run = (code) => vm.runInContext(code, ctx);
  const manifest = windowScripts.readScriptManifest(document);
  for (const file of windowScripts.scriptsForRole(role, manifest)) {
    if (file === "./app.js" || file === "./motion.bundle.js") continue;
    const resolved = path.resolve(RENDERER_DIR, file);
    if (!fs.existsSync(resolved)) continue;
    run(readNormalized(resolved));
  }
  const appSource = readNormalized(path.join(RENDERER_DIR, "app.js"))
    .replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
  run(appSource);
  run(`
    wire();
    state.view = "mail";
    state.accounts = [
      { id: "acct-1", email: "one@fixture.invalid", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }, { id: "ARCHIVE", name: "Archive", wellKnownName: "archive" }], more: [] } },
      { id: "acct-2", email: "two@fixture.invalid", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } },
    ];
    state.accountId = "acct-1";
    state.folderId = "INBOX";
    state.prefs.conversation = true;
    state.prefs.images = false;
    offerChangelog = async () => {};
    renderAccounts();
  `);

  return {
    window,
    document,
    run,
    invoked,
    createdBlobUrls,
    revokedBlobUrls,
    roStats,
    setInvokeHandler(fn) {
      invokeHandler = fn;
    },
  };
}

test("manifest role contract: reader/attachment-preview controllers load in main/reader/compose and never alter translate role", () => {
  const html = readNormalized(path.join(RENDERER_DIR, "index.html"));
  const dom = new JSDOM(html);
  const manifest = windowScripts.readScriptManifest(dom.window.document);
  dom.window.close();

  for (const role of ["main", "reader", "compose"]) {
    const scripts = windowScripts.scriptsForRole(role, manifest);
    assert.ok(scripts.includes("./reader-controller.js"), `${role} role must load ./reader-controller.js`);
    assert.ok(scripts.includes("./attachment-preview-controller.js"), `${role} role must load ./attachment-preview-controller.js`);
    assert.ok(
      scripts.indexOf("./reader-controller.js") < scripts.indexOf("./app.js"),
      `./reader-controller.js must precede ./app.js in ${role}`,
    );
    assert.ok(
      scripts.indexOf("./attachment-preview-controller.js") < scripts.indexOf("./app.js"),
      `./attachment-preview-controller.js must precede ./app.js in ${role}`,
    );
  }

  const translateScripts = windowScripts.scriptsForRole("translate", manifest);
  assert.deepEqual(
    translateScripts,
    ["../shared/translate-lang.js", "./app.js"],
    "translate role must preserve exact [translate-lang.js, app.js] contract",
  );
});

test("G3 guardrail: all check-script-extracted app.js function entrypoints remain intact", () => {
  const appJs = readNormalized(path.join(RENDERER_DIR, "app.js"));
  const extractedNames = new Set();
  for (const file of fs.readdirSync(SCRIPTS_DIR)) {
    if (!file.endsWith(".js") && !file.endsWith(".cjs")) continue;
    const src = readNormalized(path.join(SCRIPTS_DIR, file));
    for (const match of src.matchAll(/(?:functionSource|extractFunction)\s*\(\s*([^,]+),\s*["']([^"']+)["']\s*\)/g)) {
      if (!/app/i.test(match[1])) continue;
      extractedNames.add(match[2]);
    }
    for (const match of src.matchAll(/loadFunctions\s*\(\s*([^,]+),\s*\[([^\]]+)\]/g)) {
      if (!/app/i.test(match[1])) continue;
      for (const nameMatch of match[2].matchAll(/["']([^"']+)["']/g)) {
        extractedNames.add(nameMatch[1]);
      }
    }
  }
  assert.ok(extractedNames.size >= 400, `expected >= 400 extracted functions, saw ${extractedNames.size}`);
  const missing = [];
  for (const name of extractedNames) {
    if (!appJs.includes(`function ${name}(`)) missing.push(name);
  }
  assert.deepEqual(missing, [], `missing app.js function entrypoints: ${missing.join(", ")}`);
});

test("attachment-preview-controller: fast Base64->Uint8Array decode & fallback table parity", () => {
  const { decodeBase64ToUint8Array, decodeAttachmentBytes } = attachmentPreviewModule;

  // Zero-copy Uint8Array & ArrayBuffer/DataView
  const direct = Uint8Array.from([1, 2, 3, 4]);
  assert.strictEqual(decodeAttachmentBytes(direct), direct);
  assert.deepEqual(Array.from(decodeAttachmentBytes(Uint8Array.from([5, 6, 7]).buffer)), [5, 6, 7]);
  assert.deepEqual(Array.from(decodeAttachmentBytes(new DataView(Uint8Array.from([9, 8, 7, 6]).buffer, 1, 2))), [8, 7]);
  assert.deepEqual(Array.from(decodeAttachmentBytes({ type: "Buffer", data: [10, 20] })), [10, 20]);

  // Standard, URL-safe, whitespace, unpadded, and >64 KiB multi-chunk Base64
  assert.deepEqual(Array.from(decodeBase64ToUint8Array("SGVsbG8=")), [72, 101, 108, 108, 111]);
  assert.deepEqual(Array.from(decodeBase64ToUint8Array("SGVs bG8\r\n")), [72, 101, 108, 108, 111]);
  assert.deepEqual(Array.from(decodeBase64ToUint8Array("--__")), [251, 239, 255]);
  assert.deepEqual(Array.from(decodeBase64ToUint8Array("")), []);
  assert.deepEqual(Array.from(decodeBase64ToUint8Array("!!!invalid!!!")), []);
  assert.deepEqual(Array.from(decodeBase64ToUint8Array("AA==AA==")), []);
  assert.deepEqual(Array.from(decodeBase64ToUint8Array("A")), []);

  const largeBytes = new Uint8Array(96 * 1024);
  for (let i = 0; i < largeBytes.length; i += 1) largeBytes[i] = (i * 31) & 255;
  const largeB64 = Buffer.from(largeBytes).toString("base64");
  const decodedLarge = decodeAttachmentBytes({ encoding: "base64", data: largeB64 });
  assert.equal(decodedLarge.byteLength, largeBytes.byteLength);
  assert.equal(decodedLarge[0], largeBytes[0]);
  assert.equal(decodedLarge[65535], largeBytes[65535]);
  assert.equal(decodedLarge[largeBytes.length - 1], largeBytes[largeBytes.length - 1]);

  // Verify table fallback path (without Uint8Array.fromBase64 or atob)
  const moduleSource = readNormalized(path.join(RENDERER_DIR, "attachment-preview-controller.js"));
  const sandbox = { module: { exports: {} }, exports: {}, globalThis: {} };
  sandbox.globalThis = sandbox;
  vm.runInNewContext(
    `delete Uint8Array.fromBase64; const atob = undefined; ${moduleSource}`,
    sandbox,
  );
  const fallbackApi = sandbox.module.exports;
  assert.deepEqual(Array.from(fallbackApi.decodeBase64ToUint8Array("SGVsbG8=")), [72, 101, 108, 108, 111]);
  assert.deepEqual(Array.from(fallbackApi.decodeBase64ToUint8Array("--__")), [251, 239, 255]);
  assert.deepEqual(Array.from(fallbackApi.decodeBase64ToUint8Array("AA==AA==")), []);
  assert.deepEqual(Array.from(fallbackApi.decodeBase64ToUint8Array("A")), []);
});

test("attachment-preview-controller: Blob URL tracking & AbortController lifecycle leak-free", () => {
  const revoked = [];
  let seq = 0;
  const urlApi = {
    createObjectURL: () => `blob:unit-${++seq}`,
    revokeObjectURL: (u) => revoked.push(u),
  };
  const ctrl = attachmentPreviewModule.createAttachmentPreviewController({ urlApi });
  const u1 = ctrl.createBlobUrl(Uint8Array.from([1, 2]), "image/png");
  assert.equal(u1, "blob:unit-1");
  assert.equal(ctrl.getActiveUrlCount(), 1);

  const u2 = ctrl.createBlobUrl(Uint8Array.from([3, 4]), "image/png");
  assert.equal(u2, "blob:unit-2");
  assert.equal(ctrl.getActiveUrlCount(), 1);
  assert.deepEqual(revoked, ["blob:unit-1"]);

  const ac1 = ctrl.beginAbortController();
  const ac2 = ctrl.beginAbortController();
  assert.equal(ac1.signal.aborted, true);
  assert.equal(ac2.signal.aborted, false);
  assert.equal(ctrl.isActive(), true);

  ctrl.reset();
  assert.equal(ac2.signal.aborted, true);
  assert.equal(ctrl.getActiveUrlCount(), 0);
  assert.equal(ctrl.isActive(), false);
  assert.deepEqual(revoked, ["blob:unit-1", "blob:unit-2"]);
});

test("centralized Reader teardown across view switch, folder switch, account removal, and image preview retry", async (t) => {
  const fx = createRendererFixture(t, "main");
  let decodeShouldFail = true;
  fx.window.HTMLImageElement.prototype.decode = async function () {
    if (decodeShouldFail) throw new Error("transient decode error");
  };

  fx.setInvokeHandler(async (channel) => {
    if (channel === "mail:fetchAttachmentBytes") {
      return {
        success: true,
        data: { encoding: "base64", data: Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]).toString("base64") },
      };
    }
    if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") {
      return { success: true, data: { emails: [], total: 0, offset: 0, hasMoreInCache: false } };
    }
    return { success: true, data: null };
  });

  // Spy on reader sub-controller clear() hooks
  const clearCounts = { links: 0, tableColumns: 0, find: 0 };
  fx.window.morrowReaderLinks = {
    mount() {},
    clear() { clearCounts.links += 1; },
  };
  fx.window.morrowReaderTableColumns = {
    mount() {},
    clear() { clearCounts.tableColumns += 1; },
  };
  fx.window.morrowReaderFind = {
    mount() {},
    clear() { clearCounts.find += 1; },
  };

  // Seed a message & sticky metrics ResizeObserver
  fx.run(`
    const sampleEmail = {
      id: "msg-1",
      accountId: "acct-1",
      folderId: "INBOX",
      bodyEpoch: 1,
      subject: "Quarterly figures",
      from: "Alice <alice@fixture.invalid>",
      textBody: "Hello",
      bodyComplete: true,
      attachments: [{ id: "att-img-1", filename: "chart.png", mimeType: "image/png" }],
    };
    state.email = sampleEmail;
    renderReader(false);
    allowRemoteImages(sampleEmail);
  `);
  assert.equal(fx.run("isRemoteAllowed(state.email)"), true);
  assert.ok(fx.run("readerController.activeObserverCount()") >= 1, "active ResizeObserver must be tracked");

  // 1) Image preview retry flow: first decode fails -> revokes Blob URL & clears fileId; second retry succeeds
  await fx.run(`previewAttachment(state.email, state.email.attachments[0], null, null, { imageOwner: () => state.email })`);
  assert.equal(fx.run("attachmentPreviewController.getActiveUrlCount()"), 0, "failed image decode must revoke Blob URL");
  assert.equal(fx.createdBlobUrls.length, fx.revokedBlobUrls.length, "failed decode must leak 0 Blob URLs");

  decodeShouldFail = false;
  await fx.run(`previewAttachment(state.email, state.email.attachments[0], null, null, { imageOwner: () => state.email })`);
  assert.equal(fx.run("attachmentPreviewController.getActiveUrlCount()"), 1, "retry must succeed with 1 active Blob URL");
  assert.equal(fx.document.getElementById("attachment-preview").open, true);

  // 2) View switch away from Mail -> tears down preview, revokes Blob URL, clears sub-controllers, disconnects ResizeObserver
  const disconnectsBeforeView = fx.roStats.disconnected;
  fx.run(`showPrimary("calendar", "calendar-panel")`);
  assert.equal(fx.document.getElementById("attachment-preview").open, false, "view switch must close attachment preview");
  assert.equal(fx.run("attachmentPreviewController.getActiveUrlCount()"), 0, "view switch must revoke all Blob URLs");
  assert.equal(fx.createdBlobUrls.length, fx.revokedBlobUrls.length, "0 leaked Blob URLs after view switch");
  assert.equal(fx.run("attachmentPreviewController.isActive()"), false, "0 active preview controllers after view switch");
  assert.equal(fx.run("readerController.activeObserverCount()"), 0, "view switch must disconnect all sticky ResizeObservers");
  assert.ok(fx.roStats.disconnected > disconnectsBeforeView, "ResizeObserver.disconnect() must be called on view switch");
  assert.ok(clearCounts.links >= 1 && clearCounts.tableColumns >= 1 && clearCounts.find >= 1, "all reader sub-controllers cleared");

  // 3) Folder switch teardown
  fx.run(`
    showPrimary("mail", "shell");
    state.email = {
      id: "msg-2",
      accountId: "acct-1",
      folderId: "INBOX",
      bodyEpoch: 1,
      subject: "Second message",
      from: "Bob <bob@fixture.invalid>",
      textBody: "Body",
      bodyComplete: true,
      attachments: [{ id: "att-img-2", filename: "photo.png", mimeType: "image/png" }],
    };
    renderReader(false);
  `);
  await fx.run(`previewAttachment(state.email, state.email.attachments[0], null, null, { imageOwner: () => state.email })`);
  assert.equal(fx.run("attachmentPreviewController.getActiveUrlCount()"), 1);
  const linksBeforeFolder = clearCounts.links;
  const tablesBeforeFolder = clearCounts.tableColumns;
  const findBeforeFolder = clearCounts.find;
  await fx.run(`selectFolder("acct-1", "ARCHIVE")`);
  assert.equal(fx.document.getElementById("attachment-preview").open, false, "folder switch must close attachment preview");
  assert.equal(fx.run("attachmentPreviewController.getActiveUrlCount()"), 0, "folder switch must revoke all Blob URLs");
  assert.equal(fx.createdBlobUrls.length, fx.revokedBlobUrls.length, "0 leaked Blob URLs after folder switch");
  assert.ok(clearCounts.links > linksBeforeFolder);
  assert.ok(clearCounts.tableColumns > tablesBeforeFolder);
  assert.ok(clearCounts.find > findBeforeFolder);

  // 4) Compose PDF preview is preserved across Mail -> Calendar view switch, but torn down when last account is removed
  fx.run(`
    state.composePdfPreview = { session: 1, storageUrl: "compose://draft.pdf" };
    openDialog("attachment-preview");
    showPrimary("calendar", "calendar-panel");
  `);
  assert.equal(fx.document.getElementById("attachment-preview").open, true, "compose PDF preview survives mail->calendar view switch");

  // 5) Account removal teardown: removes remoteAllowed & closes preview + disconnects observers when last account removed
  fx.run(`
    state.accounts = [];
    resetRemovedAccountUiState("acct-1");
  `);
  assert.equal(fx.document.getElementById("attachment-preview").open, false, "removing last account must close preview");
  assert.equal(fx.run("attachmentPreviewController.getActiveUrlCount()"), 0);
  assert.equal(fx.run("attachmentPreviewController.isActive()"), false);
  assert.equal(fx.run("readerController.remoteAllowed.size()"), 0, "removing last account must clear remoteAllowed");
  assert.equal(fx.run("readerController.activeObserverCount()"), 0, "removing last account must disconnect all observers");
});

test("showPrimary Mail -> Calendar -> Mail restores real Find/Links sub-controllers & Sticky Observer, and cancels in-flight openMessage", async (t) => {
  const fx = createRendererFixture(t, "main");
  // Enable CSS Custom Highlight API, layout rects, and dynamic <dialog> support in JSDOM for real Find/Links controllers
  fx.window.CSS = { ...(fx.window.CSS || {}), highlights: new Map() };
  fx.window.Highlight = class MockHighlight {
    constructor(...ranges) {
      this.ranges = ranges;
    }
  };
  fx.window.HTMLElement.prototype.getClientRects = () => [{ width: 100, height: 20 }];
  if (fx.window.HTMLDialogElement) {
    fx.window.HTMLDialogElement.prototype.showModal = function () {
      this.open = true;
      this.setAttribute("open", "");
    };
    fx.window.HTMLDialogElement.prototype.close = function () {
      if (!this.open) return;
      this.open = false;
      this.removeAttribute("open");
      this.dispatchEvent(new fx.window.Event("close"));
    };
  }
  const findButtonByText = (label) => Array.from(fx.document.querySelectorAll("#reader button"))
    .find((btn) => btn.textContent.trim() === label);

  // (a) Same state.email across Mail -> Calendar -> Mail must restore real Find, Links, and Sticky Observer
  fx.run(`
    state.email = {
      id: "msg-roundtrip-1",
      accountId: "acct-1",
      folderId: "INBOX",
      bodyEpoch: 1,
      subject: "Quarterly report",
      from: "Alice <alice@fixture.invalid>",
      htmlBody: '<p>Quarterly report summary <a href="https://example.invalid/q4">View Q4</a></p>',
      textBody: "Quarterly report summary https://example.invalid/q4",
      bodyComplete: true,
    };
    renderReader(false);
  `);
  assert.ok(findButtonByText("Find in this email"), "initial render must mount Find in this email trigger");
  assert.ok(findButtonByText("Links in this email"), "initial render must mount Links in this email trigger");
  assert.ok(fx.run("readerController.activeObserverCount()") >= 1, "initial render must attach sticky ResizeObserver");

  fx.run(`showPrimary("calendar", "calendar-panel")`);
  assert.equal(fx.run("readerController.activeObserverCount()"), 0, "leaving Mail must disconnect sticky ResizeObserver");
  assert.equal(fx.run("$('reader').morrowReaderSignature"), null, "teardown must clear morrowReaderSignature");
  assert.equal(fx.run("$('reader').morrowReaderContentSignature"), null, "teardown must clear morrowReaderContentSignature");

  fx.run(`showPrimary("mail", "shell")`);
  const findBtn = findButtonByText("Find in this email");
  const linksBtn = findButtonByText("Links in this email");
  assert.ok(findBtn, "returning to Mail must restore Find in this email trigger");
  assert.ok(linksBtn, "returning to Mail must restore Links in this email trigger");
  assert.ok(fx.run("readerController.activeObserverCount()") >= 1, "returning to Mail must re-attach sticky ResizeObserver");

  // Verify the restored Find & Links controls are genuinely wired and interactive
  findBtn.click();
  assert.ok(
    fx.document.querySelector('#reader [aria-label="Find in this email"]'),
    "restored Find in this email trigger must open live Find panel",
  );
  linksBtn.click();
  assert.ok(
    fx.document.body.textContent.includes("https://example.invalid/q4")
      || fx.document.body.textContent.includes("example.invalid"),
    "restored Links in this email trigger must inspect live links",
  );

  // (b) In-flight openMessage interrupted by leaving Mail -> returning to Mail must not leave stuck loading state
  let resolveOpenEmail = null;
  fx.setInvokeHandler(async (channel) => {
    if (channel === "mail:openEmail") {
      return new Promise((resolve) => {
        resolveOpenEmail = resolve;
      });
    }
    if (channel === "mail:listFromCache" || channel === "mail:listFromNetwork") {
      return { success: true, data: { emails: [], total: 0, offset: 0, hasMoreInCache: false } };
    }
    return { success: true, data: null };
  });

  fx.run(`
    state.email = null;
    state.thread = [];
    state.emails = [{
      id: "msg-inflight-1",
      accountId: "acct-1",
      folderId: "INBOX",
      bodyEpoch: 1,
      subject: "Slow remote body",
      from: "Bob <bob@fixture.invalid>",
      bodyComplete: false,
    }];
    renderReader(false);
    globalThis.__inflightOpenPromise = openMessage("msg-inflight-1", false);
  `);

  assert.equal(fx.run("pendingOpenId"), "msg-inflight-1", "in-flight openMessage must set pendingOpenId");
  assert.equal(fx.run("pendingOpenBody"), true, "in-flight openMessage must set pendingOpenBody");
  assert.equal(fx.document.getElementById("reader").getAttribute("aria-busy"), "true", "in-flight openMessage must mark reader aria-busy");
  assert.ok(fx.document.querySelector("#reader > .body-pending"), "in-flight openMessage must render .body-pending loader");

  fx.run(`showPrimary("calendar", "calendar-panel")`);
  assert.equal(fx.run("pendingOpenId"), "", "leaving Mail must clear pendingOpenId");
  assert.equal(fx.run("pendingOpenBody"), false, "leaving Mail must clear pendingOpenBody");
  assert.equal(fx.run("pendingOpenTimer"), null, "leaving Mail must clear pendingOpenTimer");
  assert.equal(fx.run("pendingMarkRead"), null, "leaving Mail must clear pendingMarkRead");
  assert.equal(fx.document.getElementById("reader").getAttribute("aria-busy"), null, "leaving Mail must clear aria-busy");
  assert.equal(fx.document.querySelector("#reader > .body-pending"), null, "leaving Mail must clear .body-pending");

  fx.run(`showPrimary("mail", "shell")`);
  assert.equal(fx.document.getElementById("reader").getAttribute("aria-busy"), null, "returning to Mail must not restore aria-busy");
  assert.equal(fx.document.querySelector("#reader > .body-pending"), null, "returning to Mail must not leave .body-pending");

  assert.equal(typeof resolveOpenEmail, "function", "mail:openEmail must have been invoked");
  resolveOpenEmail({
    success: true,
    data: {
      email: {
        id: "msg-inflight-1",
        accountId: "acct-1",
        folderId: "INBOX",
        bodyEpoch: 1,
        subject: "Slow remote body",
        from: "Bob <bob@fixture.invalid>",
        textBody: "Late body",
        bodyComplete: true,
      },
    },
  });
  await fx.run("globalThis.__inflightOpenPromise");
  assert.equal(fx.run("pendingOpenId"), "", "late openMessage settle must keep pendingOpenId empty");
  assert.equal(fx.run("pendingOpenBody"), false, "late openMessage settle must keep pendingOpenBody false");
  assert.equal(fx.run("state.email"), null, "late openMessage settle must not clobber state.email");
  assert.equal(fx.document.querySelector("#reader > .body-pending"), null, "late openMessage settle must not leave .body-pending");

  // (c) Empty-state Mail -> Calendar -> Mail must not set morrowReaderTornDown or trigger redundant renderReader(false)
  fx.run(`
    state.email = null;
    state.thread = [];
    const reader = $("reader");
    reader.morrowReaderSignature = null;
    reader.morrowReaderContentSignature = null;
    reader.morrowReaderTornDown = false;
    reader.removeAttribute("aria-busy");
    reader.innerHTML = "";
    globalThis.__emptyReturnRenderCount = 0;
    const origRenderReader = renderReader;
    renderReader = function (...args) {
      globalThis.__emptyReturnRenderCount += 1;
      return origRenderReader.apply(this, args);
    };
    showPrimary("calendar", "calendar-panel");
    globalThis.__tornDownAfterEmptyLeave = Boolean(reader.morrowReaderTornDown);
    showPrimary("mail", "shell");
    renderReader = origRenderReader;
  `);
  assert.equal(fx.run("globalThis.__tornDownAfterEmptyLeave"), false, "empty-state leave must not set morrowReaderTornDown");
  assert.equal(fx.run("globalThis.__emptyReturnRenderCount"), 0, "empty-state Mail return must not call renderReader(false)");
});
