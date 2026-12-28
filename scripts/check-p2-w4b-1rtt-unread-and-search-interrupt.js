// P2-W4-B: Frontend 1-RTT jumpToNextUnread + search interrupt retry/bailout + morrowCancelClient ingress-strip gate.
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const ROOT = path.resolve(__dirname, "..");
const RENDERER_DIR = path.join(ROOT, "renderer");
const cancelClientModule = require("../renderer/ipc-cancel-client");
const windowScripts = require("../renderer/window-scripts");

function makeEmail(id, overrides = {}) {
  return {
    id,
    accountId: "acct-1",
    folderId: "INBOX",
    subject: `Subject ${id}`,
    from: "sender@fixture.invalid",
    fromName: "Sender",
    date: "2026-12-25T04:00:00Z",
    unread: false,
    starred: false,
    ...overrides,
  };
}

function createRendererFixture(t) {
  const html = fs.readFileSync(path.join(RENDERER_DIR, "index.html"), "utf8").replace(/\r?\n/g, "\n");
  const dom = new JSDOM(html, {
    url: "https://fixture.invalid/",
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());

  const { window } = dom;
  const { document } = window;
  const invoked = [];
  let invokeHandler = async () => ({ success: true, data: null });

  window.morrow = {
    on() { return () => {}; },
    invoke: async (channel, payload) => {
      invoked.push({ channel, payload });
      return invokeHandler(channel, payload);
    },
  };
  window.HTMLElement.prototype.scrollIntoView = () => {};
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.showModal = () => { dialog.open = true; dialog.setAttribute("open", ""); };
    dialog.close = () => {
      dialog.open = false;
      dialog.removeAttribute("open");
      dialog.dispatchEvent(new window.Event("close"));
    };
  }

  const run = (code) => vm.runInContext(code, dom.getInternalVMContext());
  const manifest = windowScripts.readScriptManifest(document);
  for (const file of windowScripts.scriptsForRole("main", manifest)) {
    if (file === "./app.js" || file === "./motion.bundle.js") continue;
    run(fs.readFileSync(path.resolve(RENDERER_DIR, file), "utf8").replace(/\r?\n/g, "\n"));
  }
  const appSource = fs.readFileSync(path.join(RENDERER_DIR, "app.js"), "utf8")
    .replace(/\r?\n/g, "\n")
    .replace(/boot\(\)\.catch\([^\n]+\);\s*$/, "");
  run(appSource);
  run(`
    wire();
    state.view = "mail";
    state.accounts = [
      { id: "acct-1", email: "one@fixture.invalid", bodyEpoch: 1, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } },
    ];
    state.accountId = "acct-1";
    state.folderId = "INBOX";
    state.prefs.conversation = false;
    offerChangelog = async () => {};
    renderAccounts();
  `);

  return {
    window,
    document,
    run,
    invoked,
    setInvokeHandler(fn) {
      invokeHandler = fn;
    },
  };
}

test("20k mailbox jumpToNextUnread uses exactly 1 IPC call with findNextUnreadAfterOffset", async (t) => {
  const f = createRendererFixture(t);
  const page0 = Array.from({ length: 200 }, (_, i) => makeEmail(`msg-${i}`, { unread: false }));
  const targetPage = Array.from({ length: 200 }, (_, i) =>
    makeEmail(`msg-${19400 + i}`, { unread: i === 50 })
  );

  f.run(`
    state.listScope = currentMailListScope();
    state.listOffset = 0;
    state.listTotal = 20000;
    state.emails = ${JSON.stringify(page0)};
    renderList();
  `);

  let listCalls = 0;
  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:listFromCache") {
      listCalls += 1;
      assert.equal(payload.findNextUnreadAfterOffset, 200);
      assert.equal(payload.cancel?.surface, "list");
      return {
        success: true,
        data: {
          emails: targetPage,
          total: 20000,
          offset: 19400,
          nextUnreadId: "msg-19450",
          nextUnreadFound: true,
        },
      };
    }
    return { success: true, data: null };
  });

  await f.run("jumpToNextUnread()");
  assert.equal(listCalls, 1, "20k mailbox Next Unread must perform exactly 1 IPC call");
  assert.equal(f.run("state.listOffset"), 19400);
  const activeRow = f.document.activeElement?.closest?.(".message-row");
  assert.equal(activeRow?.mailMessage?.id, "msg-19450");
  assert.equal(f.document.getElementById("next-unread-status")?.textContent, "");
});

test("20k mailbox jumpToNextUnread stops in 1 IPC call when nextUnreadFound is false", async (t) => {
  const f = createRendererFixture(t);
  const page0 = Array.from({ length: 200 }, (_, i) => makeEmail(`m-${i}`, { unread: false }));
  f.run(`
    state.listScope = currentMailListScope();
    state.listOffset = 0;
    state.listTotal = 20000;
    state.emails = ${JSON.stringify(page0)};
    renderList();
  `);

  let listCalls = 0;
  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:listFromCache") {
      listCalls += 1;
      assert.equal(payload.findNextUnreadAfterOffset, 200);
      return {
        success: true,
        data: { emails: [], total: 20000, offset: 200, nextUnreadFound: false },
      };
    }
    return { success: true, data: null };
  });

  await f.run("jumpToNextUnread()");
  assert.equal(listCalls, 1);
  assert.equal(f.run("state.listOffset"), 0);
  assert.equal(
    f.document.getElementById("next-unread-status")?.textContent,
    "No next unread message in this downloaded view."
  );
});

test("jumpToNextUnread degrades gracefully to legacy page-walk when nextUnreadFound is absent", async (t) => {
  const f = createRendererFixture(t);
  const page0 = Array.from({ length: 200 }, (_, i) => makeEmail(`l-${i}`, { unread: false }));
  const page200 = Array.from({ length: 200 }, (_, i) => makeEmail(`l-${200 + i}`, { unread: false }));
  const page400 = Array.from({ length: 200 }, (_, i) =>
    makeEmail(`l-${400 + i}`, { unread: i === 1 })
  );

  f.run(`
    state.listScope = currentMailListScope();
    state.listOffset = 0;
    state.listTotal = 600;
    state.emails = ${JSON.stringify(page0)};
    renderList();
  `);

  const seenPayloads = [];
  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:listFromCache") {
      seenPayloads.push(payload);
      if (payload.offset === 200) {
        return { success: true, data: { emails: page200, total: 600 } };
      }
      if (payload.offset === 400) {
        return { success: true, data: { emails: page400, total: 600 } };
      }
    }
    return { success: true, data: null };
  });

  await f.run("jumpToNextUnread()");
  assert.equal(seenPayloads.length, 2);
  assert.equal(seenPayloads[0].findNextUnreadAfterOffset, 200);
  assert.equal("findNextUnreadAfterOffset" in seenPayloads[1], false);
  assert.equal(f.run("state.listOffset"), 400);
  assert.equal(f.document.activeElement?.closest?.(".message-row")?.mailMessage?.id, "l-401");
});

test("loadList search retries once on interrupted meta, never paints false empty state, and supports bare arrays", async (t) => {
  const f = createRendererFixture(t);
  const hit1 = makeEmail("hit-1", { subject: "Quarterly Invoice" });
  const hit2 = makeEmail("hit-2", { subject: "Legacy Array Hit" });

  // 1) First search interrupted -> automatic retry succeeds -> renders hit1, never false empty state.
  let searchAttempts = 0;
  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:searchLocal") {
      searchAttempts += 1;
      assert.equal(payload.includeInterruptMeta, true);
      assert.equal(payload.cancel?.surface, "search");
      if (searchAttempts === 1) {
        return { success: true, data: { emails: [], interrupted: true } };
      }
      return { success: true, data: { emails: [hit1], interrupted: false } };
    }
    return { success: true, data: null };
  });

  f.run(`state.query = "Invoice";`);
  await f.run("loadList(false, 0)");
  assert.equal(searchAttempts, 2);
  assert.deepEqual(f.run("state.emails.map((e) => e.id)"), ["hit-1"]);
  assert.equal(f.run("state.listSearchError"), "");
  assert.ok(!f.document.getElementById("message-list").textContent.includes("No downloaded messages match"));

  // 2) Both attempts interrupted -> bailInterrupted() sets recoverable error, NEVER false empty state.
  let doubleInterruptAttempts = 0;
  f.setInvokeHandler(async (channel) => {
    if (channel === "mail:searchLocal") {
      doubleInterruptAttempts += 1;
      return { success: true, data: { emails: [], interrupted: true } };
    }
    return { success: true, data: null };
  });

  f.run(`state.query = "Budget";`);
  await f.run("loadList(false, 0)");
  assert.equal(doubleInterruptAttempts, 2, "Interrupted search must retry at most once");
  assert.ok(f.run("state.listSearchError").length > 0);
  const listText = f.document.getElementById("message-list").textContent;
  assert.ok(!listText.includes("No downloaded messages match"), "Interrupted search must never paint false empty state");
  assert.ok(listText.includes("Could not search downloaded mail."));

  // 3) Legacy bare array response still works seamlessly.
  f.setInvokeHandler(async (channel) => {
    if (channel === "mail:searchLocal") {
      return { success: true, data: [hit2] };
    }
    return { success: true, data: null };
  });

  f.run(`state.query = "Legacy";`);
  await f.run("loadList(false, 0)");
  assert.deepEqual(f.run("state.emails.map((e) => e.id)"), ["hit-2"]);
  assert.equal(f.run("state.listSearchError"), "");
});

test("morrowCancelClient preserves G2 deny_unknown_fields default and expands safely when host ingress strip is enabled", () => {
  const client = cancelClientModule.createCancelClient();
  const payload = { id: "msg-1" };
  const token = client.begin("timeline");

  // Default: deny_unknown_fields channels remain blocked until host ingress stripping is active.
  assert.equal(client.isHostIngressStripSupported(), false);
  for (const ch of ["timeline:generate", "mail:summarizeEmail", "mail:translateStart", "mail:downloadAttachment"]) {
    assert.equal(client.isAllowlistedChannel(ch), false);
    assert.equal(client.withCancel("timeline", ch, payload, token), payload);
  }

  // Enabled: all registered CancelSurface channels receive cancel metadata; unknown channels remain excluded.
  assert.equal(client.setHostIngressStripSupported(true), true);
  assert.equal(client.isHostIngressStripSupported(), true);
  for (const ch of ["timeline:generate", "mail:summarizeEmail", "mail:translateStart", "mail:downloadAttachment"]) {
    assert.equal(client.isAllowlistedChannel(ch), true);
    const wrapped = client.withCancel("timeline", ch, payload, token);
    assert.deepEqual(wrapped.cancel, { surface: "timeline", epoch: token.epoch, requestId: token.requestId });
  }
  assert.equal(client.isAllowlistedChannel("unknown:channel"), false);
  assert.equal(client.withCancel("timeline", "unknown:channel", payload, token), payload);

  client.reset();
  assert.equal(client.isHostIngressStripSupported(), false);
});

test("#search-query exposes WAI-ARIA 1.2 combobox attributes and search suggestions guard mousedown+click against double trigger", async (t) => {
  const f = createRendererFixture(t);
  const searchInput = f.document.getElementById("search-query");
  assert.equal(searchInput.getAttribute("role"), "combobox");
  assert.equal(searchInput.getAttribute("aria-controls"), "search-instant-suggest");
  assert.equal(searchInput.getAttribute("aria-autocomplete"), "list");
  assert.equal(searchInput.getAttribute("aria-expanded"), "false");

  const opened = [];
  const appliedQueries = [];
  f.run(`
    openMessage = async (id) => { globalThis.__testOpened.push(id); };
    applySearch = () => { globalThis.__testApplied.push(document.getElementById("search-query").value); };
  `);
  f.window.__testOpened = opened;
  f.window.__testApplied = appliedQueries;
  f.setInvokeHandler(async (channel) => {
    if (channel === "mail:suggestRecipients") {
      return { success: true, data: { suggestions: [{ name: "Alice", address: "alice@fixture.invalid" }] } };
    }
    if (channel === "mail:searchLocal") {
      return { success: true, data: { emails: [makeEmail("sug-1", { subject: "Quarterly Plan" })], interrupted: false } };
    }
    return { success: true, data: null };
  });

  const triggerSuggest = async (val) => {
    searchInput.value = val;
    searchInput.dispatchEvent(new f.window.Event("input", { bubbles: true }));
    await new Promise((r) => setTimeout(r, 170));
  };

  // Keyboard ArrowDown -> aria-activedescendant, Escape -> closes cleanly
  await triggerSuggest("alice");
  const box = f.document.getElementById("search-instant-suggest");
  assert.equal(box.hidden, false);
  assert.equal(searchInput.getAttribute("aria-expanded"), "true");
  searchInput.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  assert.equal(searchInput.getAttribute("aria-activedescendant"), "search-instant-option-0");
  searchInput.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  assert.equal(box.hidden, true);
  assert.equal(searchInput.getAttribute("aria-expanded"), "false");
  assert.equal(searchInput.getAttribute("aria-activedescendant"), null);

  // Keyboard ArrowDown x2 + Enter -> opens message once
  await triggerSuggest("alice");
  searchInput.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  searchInput.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  searchInput.dispatchEvent(new f.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
  assert.deepEqual(opened, ["sug-1"]);

  // Synthetic click only (touch / assistive tech) -> opens once even if clicked twice on stale node
  await triggerSuggest("alice");
  const optClick = box.querySelectorAll("[role=option]")[1];
  optClick.click();
  optClick.click();
  assert.deepEqual(opened, ["sug-1", "sug-1"]);

  // mousedown + click sequence -> prevents default on mousedown and opens once (zero double trigger)
  await triggerSuggest("alice");
  const optBoth = box.querySelectorAll("[role=option]")[1];
  const md = new f.window.MouseEvent("mousedown", { bubbles: true, cancelable: true });
  optBoth.dispatchEvent(md);
  optBoth.dispatchEvent(new f.window.MouseEvent("click", { bubbles: true, cancelable: true }));
  assert.equal(md.defaultPrevented, true);
  assert.deepEqual(opened, ["sug-1", "sug-1", "sug-1"]);

  // Synthetic click on contact suggestion applies contact address search once
  await triggerSuggest("alice");
  box.querySelectorAll("[role=option]")[0].click();
  assert.deepEqual(appliedQueries, ["alice@fixture.invalid"]);
});
