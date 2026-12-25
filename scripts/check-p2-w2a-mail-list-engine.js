// P2-W2-A: mail-list-engine.js extraction, 10k synthetic mailbox paging,
// incremental 1-row read/star DOM patch (0 full-list rebuilds), O(1) emailsById/byThread,
// filterSelection <= 2000 FIFO cap, .message-row contain: layout style, and
// 15s passive focus cooldown on refreshBodySyncStatus.
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const ROOT = path.resolve(__dirname, "..");
const RENDERER_DIR = path.join(ROOT, "renderer");
const mailListEngineModule = require("../renderer/mail-list-engine");
const windowScripts = require("../renderer/window-scripts");

function createRendererFixture(t, role = "main") {
  const html = fs.readFileSync(path.join(RENDERER_DIR, "index.html"), "utf8").replace(/\r?\n/g, "\n");
  const dom = new JSDOM(html, {
    url: `https://fixture.invalid/${role === "main" ? "" : `?role=${role}`}`,
    runScripts: "outside-only",
    pretendToBeVisual: true,
  });
  t.after(() => dom.window.close());

  const { window } = dom;
  const { document } = window;
  if (role !== "main") document.documentElement.dataset.window = role;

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
  for (const file of windowScripts.scriptsForRole(role, manifest)) {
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
    setInvokeHandler(fn) {
      invokeHandler = fn;
    },
  };
}

test("mail-list-engine manifest contract (main-only) and .message-row CSS containment", () => {
  const html = fs.readFileSync(path.join(RENDERER_DIR, "index.html"), "utf8").replace(/\r?\n/g, "\n");
  const dom = new JSDOM(html);
  const manifest = windowScripts.readScriptManifest(dom.window.document);
  dom.window.close();

  const mainScripts = windowScripts.scriptsForRole("main", manifest);
  assert.ok(mainScripts.includes("./mail-list-engine.js"), "main role must load ./mail-list-engine.js");
  assert.ok(
    mainScripts.indexOf("./mail-list-engine.js") < mainScripts.indexOf("./app.js"),
    "./mail-list-engine.js must precede ./app.js"
  );
  for (const subRole of ["reader", "compose", "translate"]) {
    const scripts = windowScripts.scriptsForRole(subRole, manifest);
    assert.equal(
      scripts.includes("./mail-list-engine.js"),
      false,
      `subwindow role=${subRole} must not load ./mail-list-engine.js`
    );
  }

  const css = fs.readFileSync(path.join(RENDERER_DIR, "app.css"), "utf8").replace(/\r?\n/g, "\n");
  const rowRuleMatch = css.match(/\.message-row\s*\{[^}]*\}/);
  assert.ok(rowRuleMatch, "renderer/app.css must define .message-row rule");
  assert.match(rowRuleMatch[0], /contain:\s*layout\s+style;/, ".message-row must declare contain: layout style;");
});

test("mail-list-engine unit: O(1) emailsById/byThread index, cross-account isolation, and filterSelection <= 2000", () => {
  const engine = mailListEngineModule.createMailListEngine();
  assert.equal(engine.MAX_FILTER_SELECTION, 2000);

  const synthetic = [];
  for (let i = 0; i < 10_000; i += 1) {
    synthetic.push({
      id: `m-${i}`,
      accountId: i % 2 === 0 ? "acct-1" : "acct-2",
      threadId: `th-${Math.floor(i / 5)}`,
      folderId: "INBOX",
      subject: `Message ${i}`,
      unread: i % 3 === 0,
      isStarred: false,
    });
  }
  const indexed = engine.syncEmails(synthetic);
  assert.equal(indexed, 10_000);
  assert.equal(engine.byId("m-0")?.subject, "Message 0");
  assert.equal(engine.byId("m-9999")?.subject, "Message 9999");
  assert.equal(engine.byId("m-4200", "acct-1")?.id, "m-4200");
  assert.equal(engine.byId("m-4200", "acct-2"), null, "cross-account lookup must fail closed");
  assert.equal(engine.byThread("acct-1", "th-0").length, 3, "acct-1 has even indices 0,2,4 in th-0");
  assert.equal(engine.byThread("acct-2", "th-0").length, 2, "acct-2 has odd indices 1,3 in th-0");

  // filterSelection bounded <= 2000 FIFO
  const sel = engine.createFilterSelection();
  assert.equal(sel instanceof Map, true);
  assert.equal(sel.limit, 2000);
  for (let i = 0; i < 2500; i += 1) {
    sel.set(`m-${i}`, { id: `m-${i}`, accountId: "acct-1" });
  }
  assert.equal(sel.size, 2000, "filterSelection must cap at 2000 entries");
  assert.equal(sel.has("m-0"), false, "oldest entries must be evicted FIFO");
  assert.equal(sel.has("m-499"), false, "500 oldest entries must be evicted FIFO");
  assert.equal(sel.has("m-500"), true, "entry 500 must be retained");
  assert.equal(sel.has("m-2499"), true, "newest entry must be retained");
});

test("10k synthetic mailbox paging + incremental 1-row read/star patch mutates 1 row with 0 full rebuilds", async (t) => {
  const f = createRendererFixture(t, "main");
  const total = 10_000;
  const mailbox = new Array(total);
  const baseMs = Date.UTC(2026, 11, 20, 12, 0, 0);
  for (let i = 0; i < total; i += 1) {
    mailbox[i] = {
      id: `m-${i}`,
      accountId: "acct-1",
      folderId: "INBOX",
      threadId: `th-${Math.floor(i / 4)}`,
      from: `Sender ${i % 50} <s${i % 50}@fixture.invalid>`,
      to: ["one@fixture.invalid"],
      subject: `Synthetic Subject #${i}`,
      snippet: `Preview snippet for message ${i}`,
      date: new Date(baseMs - i * 60_000).toISOString(),
      unread: i % 2 === 0,
      isRead: i % 2 !== 0,
      isStarred: false,
      replied: false,
      forwarded: false,
      hasAttachments: false,
    };
  }

  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:listFromCache" || channel === "mail:list") {
      const offset = Number.isInteger(payload?.offset) && payload.offset >= 0 ? payload.offset : 0;
      const pageSize = 200;
      const slice = mailbox.slice(offset, offset + pageSize).map((row) => ({ ...row }));
      return {
        success: true,
        data: {
          emails: slice,
          total,
          offset,
          initialSyncDone: true,
          geometry: { pageSize },
        },
      };
    }
    return { success: true, data: null };
  });

  // Load page 0 (rows 0..199) and deep page offset 4200 (rows 4200..4399)
  await f.run(`loadList(false, 0)`);
  assert.equal(f.run(`state.emails.length`), 200);
  assert.equal(f.run(`state.listTotal`), 10_000);
  assert.equal(f.run(`mailListEngine.byId("m-42")?.subject`), "Synthetic Subject #42");

  await f.run(`loadList(false, 4200)`);
  assert.equal(f.run(`state.listOffset`), 4200);
  assert.equal(f.run(`state.emails.length`), 200);
  assert.equal(f.run(`state.emails[0].id`), "m-4200");
  assert.equal(f.run(`mailListEngine.byId("m-4250", "acct-1")?.id`), "m-4250");
  assert.equal(f.run(`mailListEngine.byId("m-4250", "acct-2")`), null);

  // Instrument messageRow builder and snapshot all 200 DOM row nodes before incremental patch
  f.run(`
    globalThis.__builtRowCalls = 0;
    const __origMessageRow = messageRow;
    messageRow = function (...args) {
      globalThis.__builtRowCalls += 1;
      return __origMessageRow.apply(this, args);
    };
    globalThis.__beforeNodes = Array.from(document.querySelectorAll("#message-list .message-row"));
  `);
  assert.equal(f.run(`globalThis.__beforeNodes.length`), 200);

  // Incremental 1-row read + star patch via renderList(patchHint)
  f.run(`
    renderList({
      accountId: "acct-1",
      id: "m-4250",
      patch: { unread: false, isStarred: true },
    });
  `);

  assert.equal(f.run(`globalThis.__builtRowCalls`), 0, "incremental patch must trigger 0 full-list or row rebuilds");
  const domCheck = f.run(`(() => {
    const afterNodes = Array.from(document.querySelectorAll("#message-list .message-row"));
    let sameNodes = 0;
    let unreadChanged = 0;
    let starredChanged = 0;
    for (let i = 0; i < afterNodes.length; i += 1) {
      if (afterNodes[i] === globalThis.__beforeNodes[i]) sameNodes += 1;
      const msg = afterNodes[i].mailMessage;
      const btn = afterNodes[i].querySelector("button.message");
      const starBtn = afterNodes[i].querySelector(".row-star-overlay button");
      if (msg.id === "m-4250") {
        if (!btn.classList.contains("unread") && msg.unread === false) unreadChanged += 1;
        if (starBtn?.getAttribute("aria-pressed") === "true" && msg.isStarred === true) starredChanged += 1;
      }
    }
    const cached = messageRows.get("acct-1\\0m-4250");
    return {
      afterLen: afterNodes.length,
      sameNodes,
      unreadChanged,
      starredChanged,
      stampUnreadBit: cached?.stamp?.split("\\x01")[8],
    };
  })()`);

  assert.equal(domCheck.afterLen, 200);
  assert.equal(domCheck.sameNodes, 200, "all 200 DOM row nodes must be reused without list rebuild");
  assert.equal(domCheck.unreadChanged, 1, "target row m-4250 must be patched to read");
  assert.equal(domCheck.starredChanged, 1, "target row m-4250 must be patched to starred");
  assert.equal(domCheck.stampUnreadBit, "0", "cached rowRenderStamp unread flag must update in place");

  // Selection + thread helpers use O(1) mailListEngine.byId / byThread
  const selectionCheck = f.run(`(() => {
    state.selectedIds = ["m-4250", "m-4251"];
    const picked = selectedMessages();
    const withMembers = withSelectionMembers(picked[0]);
    return {
      pickedIds: picked.map((row) => row.id),
      memberIds: withMembers.members.map((row) => row.id),
    };
  })()`);
  assert.deepEqual(Array.from(selectionCheck.pickedIds), ["m-4250", "m-4251"]);
  assert.deepEqual(Array.from(selectionCheck.memberIds), ["m-4248", "m-4249", "m-4250", "m-4251"]);

  // Renderer filterSelection enforces <= 2000 cap
  const filterCap = JSON.parse(f.run(`JSON.stringify((() => {
    filterSelection.clear();
    for (let i = 0; i < 2300; i += 1) {
      filterSelection.set("f-" + i, { id: "f-" + i, accountId: "acct-1" });
    }
    return {
      isMap: filterSelection instanceof Map,
      size: filterSelection.size,
      hasOldest: filterSelection.has("f-0"),
      hasBoundary: filterSelection.has("f-300"),
      hasNewest: filterSelection.has("f-2299"),
    };
  })())`));
  assert.deepEqual(filterCap, {
    isMap: true,
    size: 2000,
    hasOldest: false,
    hasBoundary: true,
    hasNewest: true,
  });
});

test("refreshBodySyncStatus enforces 15s passive focus cooldown while preserving explicit refresh and sync events", async (t) => {
  const f = createRendererFixture(t, "main");
  let bodySyncCalls = 0;
  f.setInvokeHandler(async (channel) => {
    if (channel === "mail:getBodySyncStatus") {
      bodySyncCalls += 1;
      return { success: true, data: { running: false, pending: 0, total: 10 } };
    }
    return { success: true, data: null };
  });

  // Control Date.now inside the VM for deterministic cooldown testing
  f.run(`
    globalThis.__now = 1_700_000_000_000;
    Date.now = () => globalThis.__now;
    lastBodySyncRefreshAt = 0;
  `);

  // 1. Explicit boot/manual refresh runs immediately
  await f.run(`refreshBodySyncStatus()`);
  assert.equal(bodySyncCalls, 1);

  // 2. Passive focus within 15s is suppressed
  f.run(`globalThis.__now += 5_000;`);
  await f.run(`refreshBodySyncStatus({ passive: true })`);
  assert.equal(bodySyncCalls, 1, "passive focus within 15s must not invoke mail:getBodySyncStatus");

  // 3. Explicit refresh within 15s still runs immediately
  await f.run(`refreshBodySyncStatus()`);
  assert.equal(bodySyncCalls, 2, "explicit refreshBodySyncStatus must bypass passive focus cooldown");

  // 4. Live sync event (acceptBodySync) resets the passive cooldown window
  f.run(`
    globalThis.__now += 10_000;
    acceptBodySync({ session: "sync-1", sequence: 1, startedAt: 1, accounts: [] });
    globalThis.__now += 10_000;
  `);
  await f.run(`refreshBodySyncStatus({ passive: true })`);
  assert.equal(bodySyncCalls, 2, "acceptBodySync push event must refresh cooldown timestamp");

  // 5. After 15s since last update, passive focus runs again
  f.run(`globalThis.__now += 6_000;`);
  await f.run(`refreshBodySyncStatus({ passive: true })`);
  assert.equal(bodySyncCalls, 3, "passive focus after >=15s cooldown must invoke mail:getBodySyncStatus");
});
