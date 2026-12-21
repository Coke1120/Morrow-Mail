"use strict";
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function loadAppJsWithoutAutoBoot() {
  return fs
    .readFileSync(path.join(root, "renderer", "app.js"), "utf8")
    .replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
}

function bootHarness(url = "https://fixture.invalid/") {
  const html = fs.readFileSync(path.join(root, "renderer", "index.html"), "utf8");
  const dom = new JSDOM(html, { url, pretendToBeVisual: true, runScripts: "outside-only" });
  const win = dom.window;
  win.HTMLElement.prototype.scrollIntoView = () => {};
  win.HTMLElement.prototype.getClientRects = () => [{ left: 0, top: 0, right: 120, bottom: 20, width: 120, height: 20 }];
  win.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} };
  win.requestAnimationFrame = (cb) => { cb(); return 1; };
  win.cancelAnimationFrame = () => {};
  if (!win.HTMLDialogElement.prototype.showModal) {
    win.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
    win.HTMLDialogElement.prototype.close = function () { this.open = false; this.dispatchEvent(new win.Event("close")); };
  }
  const ctx = dom.getInternalVMContext();
  win.morrowComposePolicy = require(path.join(root, "shared", "compose-policy"));
  win.morrowMailContextOwner = require(path.join(root, "shared", "mail-context-owner"));
  win.morrowMailColumns = require(path.join(root, "shared", "mail-columns"));
  for (const script of ["mail-html-sanitizer", "compose-format", "reader-find"]) {
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", `${script}.js`), "utf8"), ctx);
  }
  vm.runInContext(loadAppJsWithoutAutoBoot(), ctx);
  vm.runInContext("if (typeof refreshMailVacation === 'function') refreshMailVacation = async () => {};", ctx);
  return { dom, win, doc: win.document, run: (code) => vm.runInContext(code, ctx) };
}

async function testBug1SelectionAndDeleteGuards() {
  const h = bootHarness();
  try {
    h.run(`
      state.view = "mail";
      state.accounts = [{ id: "a1", email: "me@a.test", platform: "imap", bodyEpoch: 1, folders: [{ id: "INBOX", name: "Inbox" }] }];
      state.accountId = "a1";
      state.folderId = "INBOX";
      state.prefs.conversation = false;
      state.prefs.mailView = { layout: "right" };
      state.emails = [
        { id: "m1", accountId: "a1", folderId: "INBOX", subject: "One", from: "alice@a.test", bodyEpoch: 1, textBody: "Alpha body", bodyComplete: true },
        { id: "m2", accountId: "a1", folderId: "INBOX", subject: "Two", from: "bob@a.test", bodyEpoch: 1, textBody: "Beta body", bodyComplete: true },
      ];
      state.email = null;
      state.thread = [];
      state.selectedIds = [];
      state.selectionAnchor = "";
      globalThis.__deleted = 0;
      call = async (ch, payload) => {
        if (ch === "mail:openEmail") {
          const email = state.emails.find(row => row.id === payload?.emailId);
          return { email: email ? { ...email } : null, threadMessages: [] };
        }
        if (ch === "mail:delete" || ch === "mail:deleteBatch") globalThis.__deleted += 1;
        return {};
      };
    `);

    const sendKey = (targetExpr, key, opts = {}) => {
      const ev = h.run(`(() => {
        const t = ${targetExpr};
        const e = new KeyboardEvent("keydown", ${JSON.stringify({ key, bubbles: true, cancelable: true, ...opts })});
        Object.defineProperty(e, "target", { value: t });
        onSelectionKey(e);
        return { prevented: e.defaultPrevented, selected: state.selectedIds.slice(), action: mailShortcut(e, mailShortcutContext(e)) };
      })()`);
      return ev;
    };

    // (a) Open via real openMessage() so #reader > h2 receives focus:
    //     Cmd/Ctrl+A must NOT hijack list selection, while Delete/Backspace with no selection STILL returns "delete".
    await h.run(`openMessage("m1", true)`);
    const focusedIsHeading = h.run(`document.activeElement === document.querySelector("#reader > h2")`);
    assert.equal(focusedIsHeading, true, "real openMessage() must focus #reader > h2");

    for (const mod of [{ metaKey: true }, { ctrlKey: true }]) {
      const res = sendKey(`document.querySelector("#reader > h2")`, "a", mod);
      assert.equal(res.prevented, false, "Cmd/Ctrl+A on focused #reader > h2 must allow native selection");
      assert.deepEqual(Array.from(res.selected), [], "Cmd/Ctrl+A on focused #reader > h2 must not select message list");
    }
    for (const k of ["Backspace", "Delete"]) {
      const res = sendKey(`document.querySelector("#reader > h2")`, k);
      assert.equal(res.action, "delete", `${k} on focused #reader > h2 with no selection must return "delete"`);
    }

    // Also verify child content inside #reader behaves the same way when no text is selected.
    const reader = h.doc.getElementById("reader");
    const readerChild = h.doc.createElement("p");
    readerChild.textContent = "Email body text";
    reader.appendChild(readerChild);
    for (const mod of [{ metaKey: true }, { ctrlKey: true }]) {
      const res = sendKey(`document.querySelector("#reader p")`, "a", mod);
      assert.equal(res.prevented, false, "Cmd/Ctrl+A in #reader must allow native selection");
      assert.deepEqual(Array.from(res.selected), [], "Cmd/Ctrl+A in #reader must not select message list");
    }
    for (const k of ["Backspace", "Delete"]) {
      const res = sendKey(`document.querySelector("#reader p")`, k);
      assert.equal(res.action, "delete", `${k} inside #reader with no selection must return "delete"`);
    }

    // (b) Non-collapsed selection inside #reader must block Backspace/Delete.
    h.run(`(() => {
      globalThis.__origGetSelection = window.getSelection;
      const node = document.querySelector("#reader p");
      window.getSelection = () => ({ isCollapsed: false, anchorNode: node, toString: () => "Email body" });
    })()`);
    try {
      for (const k of ["Backspace", "Delete"]) {
        const res = sendKey(`document.querySelector("#reader p")`, k);
        assert.equal(res.action, "", `${k} inside #reader with non-collapsed selection must return ""`);
      }
    } finally {
      h.run(`window.getSelection = globalThis.__origGetSelection;`);
    }

    // (c) Open menus/popovers must block both Cmd/Ctrl+A and Delete/Backspace.
    const assertMenuBlocked = (label) => {
      for (const mod of [{ metaKey: true }, { ctrlKey: true }]) {
        const res = sendKey(`document.body`, "a", mod);
        assert.equal(res.prevented, false, `Cmd/Ctrl+A with ${label} open must not hijack`);
        assert.deepEqual(Array.from(res.selected), [], `Cmd/Ctrl+A with ${label} open must not select message list`);
      }
      for (const k of ["Backspace", "Delete"]) {
        assert.equal(sendKey(`document.body`, k).action, "", `${k} with ${label} open must be blocked`);
      }
    };

    for (const menuId of ["organize-menu", "mail-view-menu", "mail-column-menu"]) {
      let menuEl = h.doc.getElementById(menuId);
      const created = !menuEl;
      if (created) {
        menuEl = h.doc.createElement("div");
        menuEl.id = menuId;
        menuEl.setAttribute("role", "menu");
        h.doc.body.appendChild(menuEl);
      }
      const prevHidden = menuEl.hidden;
      menuEl.hidden = false;
      try {
        assertMenuBlocked(`#${menuId}`);
      } finally {
        menuEl.hidden = prevHidden;
        if (created) menuEl.remove();
      }
    }

    // .compact-menu:popover-open fallback via morrowCompactMail.hasOpenPanel
    h.run(`window.morrowCompactMail = { hasOpenPanel: () => true };`);
    try {
      assertMenuBlocked("morrowCompactMail.hasOpenPanel()");
    } finally {
      h.run(`window.morrowCompactMail = { hasOpenPanel: () => false };`);
    }

    // Native :popover-open element (without morrowCompactMail)
    h.run(`(() => {
      const origQs = document.querySelector.bind(document);
      globalThis.__origQs = origQs;
      document.querySelector = (sel) => sel === ".compact-menu:popover-open" ? document.body : origQs(sel);
    })()`);
    try {
      assertMenuBlocked(".compact-menu:popover-open");
    } finally {
      h.run(`document.querySelector = globalThis.__origQs;`);
    }

    // Open <dialog>: must not hijack Cmd+A
    const dlg = h.doc.createElement("dialog");
    h.doc.body.appendChild(dlg);
    dlg.open = true;
    assert.equal(sendKey(`document.body`, "a", { metaKey: true }).prevented, false);
    dlg.open = false;
    dlg.remove();

    // Positive control: message-list target with no menu/dialog DOES select all visible messages.
    const listRes = sendKey(`document.getElementById("message-list")`, "a", { metaKey: true });
    assert.equal(listRes.prevented, true, "Cmd+A on #message-list must select all visible");
    assert.deepEqual(Array.from(listRes.selected), ["m1", "m2"]);
  } finally {
    h.dom.window.close();
  }

  // Standalone Reader window must never hijack Cmd+A / Ctrl+A.
  const hr = bootHarness("https://fixture.invalid/?role=reader");
  try {
    hr.run(`
      state.view = "mail";
      state.emails = [{ id: "m1", accountId: "a1", folderId: "INBOX", subject: "One" }];
      state.selectedIds = [];
    `);
    const res = hr.run(`(() => {
      const e = new KeyboardEvent("keydown", { key: "a", metaKey: true, bubbles: true, cancelable: true });
      Object.defineProperty(e, "target", { value: document.body });
      onSelectionKey(e);
      return { prevented: e.defaultPrevented, selected: state.selectedIds.slice() };
    })()`);
    assert.equal(res.prevented, false, "standalone Reader window must not hijack Cmd+A");
    assert.deepEqual(Array.from(res.selected), []);
  } finally {
    hr.dom.window.close();
  }
}

function testBug2RemoteImageSrcsParity() {
  const appJs = fs.readFileSync(path.join(root, "renderer", "app.js"), "utf8");
  const marker = "function remoteImageSrcs(";
  const start = appJs.indexOf(marker);
  assert.ok(start >= 0);
  const bodyStart = appJs.indexOf("{", start);
  let depth = 0;
  let i = bodyStart;
  for (; i < appJs.length; i++) {
    if (appJs[i] === "{") depth++;
    else if (appJs[i] === "}" && --depth === 0) { i++; break; }
  }
  const bareFn = vm.runInNewContext(`(${appJs.slice(start, i)})`, {});
  const h = bootHarness();
  try {
    for (const runCheck of [
      (s) => JSON.parse(JSON.stringify(bareFn(s))),
      (s) => JSON.parse(h.run(`JSON.stringify(remoteImageSrcs(${JSON.stringify(s)}))`)),
    ]) {
      assert.deepEqual(
        runCheck('<style>.box { background-image: url("https://cdn.example/Quarter 4.png"); }</style>'),
        [{ src: "https://cdn.example/Quarter%204.png", alt: "" }],
        "CSS background-image with space must match mailRemoteUrl"
      );
      assert.deepEqual(
        runCheck('<img src="https://cdn.example/a\nb.png">'),
        [],
        "img src with newline must be rejected to match mailRemoteUrl"
      );
      assert.deepEqual(
        runCheck('<img src="https://cdn.example/Quarter 4.png">'),
        [{ src: "https://cdn.example/Quarter%204.png", alt: "" }]
      );
    }
    // Inline style attribute with HTML-encoded &quot; (decoded by DOM parser).
    assert.deepEqual(
      JSON.parse(h.run(`JSON.stringify(remoteImageSrcs('<div style="background-image: url(&quot;https://cdn.example/Quarter 4.png&quot;)">x</div>'))`)),
      [{ src: "https://cdn.example/Quarter%204.png", alt: "" }]
    );

    // Confirm rendered sanitizer & remote gate agree on both cases.
    const gate = h.run(`(() => {
      state.accounts = [{ id: "a1", email: "me@a.test", platform: "imap", bodyEpoch: 1, folders: [{ id: "INBOX", name: "Inbox" }] }];
      state.accountId = "a1";
      state.folderId = "INBOX";
      state.prefs.images = false;
      state.remoteAllowed = {};
      const probe = (html) => {
        const box = document.createElement("div");
        renderRemoteGate(box, { id: "e1", accountId: "a1", htmlBody: html, textBody: "x" });
        const hasBtn = [...box.querySelectorAll("button")].some(b => /load remote/i.test(b.textContent));
        return { hasBtn, report: window.morrowMailSanitizer.lastSerializeReport() };
      };
      const bgHtml = '<style>.box { background-image: url("https://cdn.example/Quarter 4.png"); }</style><div class="box">x</div>';
      const nlHtml = '<img src="https://cdn.example/a\\nb.png">';
      const bgCalls = [];
      const origCreate = document.createElement.bind(document);
      document.createElement = (tag) => {
        const node = origCreate(tag);
        if (tag === "div" && node.style?.setProperty) {
          const origSet = node.style.setProperty.bind(node.style);
          node.style.setProperty = (k, v, p) => { bgCalls.push([k, v]); return origSet(k, v, p); };
        }
        return node;
      };
      try {
        const bgRoot = origCreate("div");
        window.morrowMailSanitizer.append(bgRoot, bgHtml, "received", { remoteImages: true });
      } finally {
        document.createElement = origCreate;
      }
      const nlRoot = document.createElement("div");
      const nlReport = window.morrowMailSanitizer.append(nlRoot, nlHtml, "received", { remoteImages: false });
      return {
        bgBanner: probe(bgHtml).hasBtn,
        bgAllowed: bgCalls.some(([k, v]) => k === "background-image" && v.includes("Quarter 4.png")),
        nlBanner: probe(nlHtml).hasBtn,
        nlReport,
      };
    })()`);
    assert.equal(gate.bgBanner, true, "Quarter 4.png background-image must show Load remote banner");
    assert.equal(gate.bgAllowed, true, "Quarter 4.png background-image is loaded by sanitizer");
    assert.equal(gate.nlBanner, false, "newline img src must not show Load remote banner");
    assert.equal(gate.nlReport.blockedRemoteImages, 0, "sanitizer rejects newline img src as unsupported");
    assert.equal(gate.nlReport.unsupportedImages, 1);
  } finally {
    h.dom.window.close();
  }
}

async function testBug3SelectFolderCrossAccountFilterReset() {
  const h = bootHarness();
  try {
    h.run(`
      state.accounts = [
        { id: "a1", email: "one@a.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }, { id: "Sent", wellKnownName: "sent", name: "Sent" }], more: [] } },
        { id: "a2", email: "two@b.test", platform: "imap", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", wellKnownName: "inbox", name: "Inbox" }], more: [] } },
      ];
      state.accountId = "a1";
      state.folderId = "INBOX";
      state.recipientFilter = { address: "alice@a.test", field: "to" };
      state.hasFilesOnly = true;
      state.toMeOnly = true;
      state.senderFilter = "boss@a.test";
      call = async (ch) => ch === "mail:listFromCache" ? { emails: [], total: 0, initialSyncDone: true } : {};
    `);
    // Same-account folder switch (!reveal) clears senderFilter (#1374) and preserves recipientFilter/hasFilesOnly/toMeOnly.
    await h.run(`selectFolder("a1", "Sent")`);
    const sameAcc = JSON.parse(h.run(`JSON.stringify({ recipientFilter: state.recipientFilter, hasFilesOnly: state.hasFilesOnly, toMeOnly: state.toMeOnly, senderFilter: state.senderFilter })`));
    assert.deepEqual(sameAcc, { recipientFilter: { address: "alice@a.test", field: "to" }, hasFilesOnly: true, toMeOnly: true, senderFilter: "" });

    // Cross-account switch (!reveal) resets recipientFilter, hasFilesOnly, toMeOnly, and senderFilter.
    h.run(`state.senderFilter = "boss@a.test";`);
    await h.run(`selectFolder("a2", "INBOX")`);
    const crossAcc = JSON.parse(h.run(`JSON.stringify({ recipientFilter: state.recipientFilter, hasFilesOnly: state.hasFilesOnly, toMeOnly: state.toMeOnly, senderFilter: state.senderFilter })`));
    assert.deepEqual(crossAcc, { recipientFilter: null, hasFilesOnly: false, toMeOnly: false, senderFilter: "" });
  } finally {
    h.dom.window.close();
  }
}

(async () => {
  await testBug1SelectionAndDeleteGuards();
  testBug2RemoteImageSrcsParity();
  await testBug3SelectFolderCrossAccountFilterReset();
  console.log("check-1382-renderer-bugs: ok");
})().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
