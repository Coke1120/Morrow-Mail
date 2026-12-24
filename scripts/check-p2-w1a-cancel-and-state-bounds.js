// P2-W1-A: CancelToken client, P0-1 remoteAllowed bounds/prototype gate,
// P1-1 revealId 1-RTT offset + interrupt retry, P1-5 8 bounded maps, P1-6 Reader seed fence.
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

const tick = () => new Promise((resolve) => setImmediate(resolve));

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
      { id: "acct-2", email: "two@fixture.invalid", bodyEpoch: 3, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } },
    ];
    state.accountId = "acct-1";
    state.folderId = "INBOX";
    state.prefs.conversation = false;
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

test("ipc-cancel-client UMD API, manifest registration, allowlist G2 protection, and setBoundedMap", () => {
  const html = fs.readFileSync(path.join(RENDERER_DIR, "index.html"), "utf8").replace(/\r?\n/g, "\n");
  const dom = new JSDOM(html);
  const manifest = windowScripts.readScriptManifest(dom.window.document);
  dom.window.close();

  for (const role of ["main", "reader", "compose"]) {
    const scripts = windowScripts.scriptsForRole(role, manifest);
    assert.ok(scripts.includes("./ipc-cancel-client.js"), `role=${role} must load ./ipc-cancel-client.js`);
    assert.ok(scripts.indexOf("./ipc-cancel-client.js") < scripts.indexOf("./app.js"), `ipc-cancel-client.js must precede app.js for role=${role}`);
  }
  assert.deepEqual(
    windowScripts.scriptsForRole("translate", manifest),
    ["../shared/translate-lang.js", "./app.js"],
    "translate role preserves its minimal manifest contract"
  );

  const client = cancelClientModule.createCancelClient();
  const t1 = client.begin("list");
  assert.equal(t1.surface, "list");
  assert.equal(t1.epoch, 1);
  assert.equal(t1.isCurrent(), true);
  assert.equal(t1.signal?.aborted, false);

  const t2 = client.begin("list");
  assert.equal(t2.epoch, 2);
  assert.equal(t1.isCurrent(), false);
  assert.equal(t1.signal?.aborted, true);
  assert.equal(t2.isCurrent(), true);

  const bumped = client.bump("list");
  assert.equal(bumped, 3);
  assert.equal(t2.isCurrent(), false);
  assert.equal(t2.signal?.aborted, true);

  // Allowlist G2: mail/search/read channels receive cancel; deny_unknown_fields channels do NOT.
  const basePayload = { accountId: "acct-1", folderId: "INBOX", offset: 0 };
  const t3 = client.begin("list");
  const decorated = client.withCancel("list", "mail:listFromCache", basePayload, t3);
  assert.notEqual(decorated, basePayload);
  assert.equal("cancel" in basePayload, false);
  assert.deepEqual(decorated.cancel, { surface: "list", epoch: t3.epoch, requestId: t3.requestId });

  for (const blockedChannel of [
    "aiDraftWrite:generate",
    "timeline:generate",
    "mail:summarize",
    "mail:translate",
    "composeAssist:draft",
  ]) {
    const out = client.withCancel("timeline", blockedChannel, basePayload, t3);
    assert.equal(out, basePayload, `${blockedChannel} must never receive cancel metadata`);
    assert.equal("cancel" in out, false);
  }

  // setBoundedMap FIFO cap
  const m = new Map();
  for (let i = 0; i < 10; i += 1) cancelClientModule.setBoundedMap(m, `k${i}`, i, 4);
  assert.deepEqual([...m.keys()], ["k6", "k7", "k8", "k9"]);
});

test("[P0-1] state.remoteAllowed uses bounded Map(512), blocks prototype bypass, and purges on account/epoch changes", (t) => {
  const f = createRendererFixture(t);

  assert.equal(f.run("state.remoteAllowed instanceof Map"), true);

  // Prototype bypass IDs MUST fail closed (false) and block remote images in Reader.
  for (const hostileId of ["constructor", "toString", "valueOf", "__proto__"]) {
    assert.equal(
      f.run(`isRemoteAllowed({ id: ${JSON.stringify(hostileId)}, accountId: "acct-1", bodyEpoch: 1 })`),
      false,
      `Hostile id ${hostileId} must fail closed`
    );
  }
  f.run(`
    state.email = {
      id: "constructor",
      accountId: "acct-1",
      bodyEpoch: 1,
      subject: "Prototype bypass probe",
      htmlBody: '<img src="https://tracker.fixture.invalid/pixel.png">',
    };
    renderReader(false);
  `);
  assert.equal(f.document.querySelector("#reader .body img"), null);
  assert.ok(f.document.querySelector("#reader .remote-gate button"));

  // Missing accountId or mismatched/invalid bodyEpoch MUST fail closed.
  assert.equal(f.run(`isRemoteAllowed({ id: "m1", bodyEpoch: 1 })`), false);
  assert.equal(f.run(`isRemoteAllowed({ id: "m1", accountId: "acct-1", bodyEpoch: 99 })`), false);
  assert.equal(f.run(`isRemoteAllowed({ id: "m1", accountId: "acct-1", bodyEpoch: "1" })`), false);
  assert.equal(f.run(`allowRemoteImages({ id: "m1" })`), false);

  // FIFO cap at 512.
  f.run(`
    for (let i = 0; i < 600; i += 1) {
      allowRemoteImages({ id: "m-" + i, accountId: "acct-1", bodyEpoch: 1 });
    }
  `);
  assert.equal(f.run("state.remoteAllowed.size"), 512);
  assert.equal(f.run(`isRemoteAllowed({ id: "m-0", accountId: "acct-1", bodyEpoch: 1 })`), false);
  assert.equal(f.run(`isRemoteAllowed({ id: "m-87", accountId: "acct-1", bodyEpoch: 1 })`), false);
  assert.equal(f.run(`isRemoteAllowed({ id: "m-88", accountId: "acct-1", bodyEpoch: 1 })`), true);
  assert.equal(f.run(`isRemoteAllowed({ id: "m-599", accountId: "acct-1", bodyEpoch: 1 })`), true);

  // Cross-account isolation & purge on resetRemovedAccountUiState.
  f.run(`allowRemoteImages({ id: "keep-me", accountId: "acct-2", bodyEpoch: 3 });`);
  assert.equal(f.run(`isRemoteAllowed({ id: "keep-me", accountId: "acct-2", bodyEpoch: 3 })`), true);
  f.run(`
    state.accounts = state.accounts.filter((a) => a.id !== "acct-1");
    resetRemovedAccountUiState("acct-1");
  `);
  assert.equal(f.run(`isRemoteAllowed({ id: "m-599", accountId: "acct-1", bodyEpoch: 1 })`), false);
  assert.equal(f.run(`isRemoteAllowed({ id: "keep-me", accountId: "acct-2", bodyEpoch: 3 })`), true);

  // Local Folders (__morrow_local__) remoteAllowed entries survive acceptBodyAccounts
  // and removing the last remote account, and only clear when no mailAccounts remain.
  f.run(`
    state.localAccount = {
      id: "__morrow_local__",
      email: "Local Folders",
      folders: { primary: [{ id: "local-inbox", name: "Local", wellKnownName: "inbox" }], more: [] },
    };
    allowRemoteImages({ id: "local-msg-1", accountId: "__morrow_local__" });
    allowRemoteImages({ id: "keep-me", accountId: "acct-2", bodyEpoch: 3 });
  `);
  assert.equal(f.run(`isRemoteAllowed({ id: "local-msg-1", accountId: "__morrow_local__" })`), true);
  assert.equal(f.run(`isRemoteAllowed({ id: "keep-me", accountId: "acct-2", bodyEpoch: 3 })`), true);

  // bodyEpoch rotation via acceptBodyAccounts purges stale-epoch remote entries but keeps Local Folders.
  f.run(`
    acceptBodyAccounts([{ id: "acct-2", email: "two@fixture.invalid", bodyEpoch: 4, folders: { primary: [{ id: "INBOX", name: "Inbox", wellKnownName: "inbox" }], more: [] } }]);
  `);
  assert.equal(f.run(`isRemoteAllowed({ id: "keep-me", accountId: "acct-2", bodyEpoch: 3 })`), false);
  assert.equal(f.run(`isRemoteAllowed({ id: "keep-me", accountId: "acct-2", bodyEpoch: 4 })`), false);
  assert.equal(f.run(`isRemoteAllowed({ id: "local-msg-1", accountId: "__morrow_local__" })`), true);

  // Removing the last remote account purges that account while preserving Local Folders.
  f.run(`
    allowRemoteImages({ id: "acct2-msg", accountId: "acct-2", bodyEpoch: 4 });
    state.accounts = [];
    resetRemovedAccountUiState("acct-2");
  `);
  assert.equal(f.run(`isRemoteAllowed({ id: "acct2-msg", accountId: "acct-2", bodyEpoch: 4 })`), false);
  assert.equal(f.run(`isRemoteAllowed({ id: "local-msg-1", accountId: "__morrow_local__" })`), true);

  // Removing all accounts including Local Folders clears remoteAllowed completely.
  f.run(`
    state.localAccount = null;
    resetRemovedAccountUiState("__morrow_local__");
  `);
  assert.equal(f.run("state.remoteAllowed.size"), 0);
});

test("[P1-1] showSearchResultInFolder uses 1-RTT page.offset (4200) and retries once on interrupted", async (t) => {
  const f = createRendererFixture(t);
  let attempts = 0;
  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:listFromCache") {
      attempts += 1;
      if (attempts === 1) {
        return { success: true, data: { emails: [], total: 0, interrupted: true } };
      }
      return {
        success: true,
        data: {
          offset: 4200,
          total: 5000,
          initialSyncDone: true,
          emails: [
            { id: "target-4350", accountId: "acct-1", folderId: "INBOX", subject: "Deep Match", from: "a@b.c", date: "2026-12-01T00:00:00Z" },
          ],
        },
      };
    }
    return { success: true, data: null };
  });

  f.run(`
    state.query = "Deep Match";
    state.listOffset = 0;
  `);
  await f.run(`showSearchResultInFolder({ id: "target-4350", accountId: "acct-1", folderId: "INBOX" })`);

  const listCalls = f.invoked.filter((c) => c.channel === "mail:listFromCache");
  assert.equal(listCalls.length, 2, "Expected 1 interrupted attempt + 1 retry");
  assert.equal(listCalls[0].payload.offset, 0);
  assert.equal(listCalls[0].payload.revealId, "target-4350");
  assert.equal(listCalls[0].payload.cancel?.surface, "list");
  assert.equal(listCalls[1].payload.offset, 0);
  assert.equal(listCalls[1].payload.revealId, "target-4350");
  assert.equal(f.run("state.listOffset"), 4200);
  assert.equal(f.run("state.emails[0]?.id"), "target-4350");
});

test("[P1-6] loadReaderWindowSeed fences concurrent seeds with openGen + message_body CancelToken", async (t) => {
  const f = createRendererFixture(t, "reader");
  const resolvers = new Map();
  const readMarks = [];
  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:openEmail") {
      return new Promise((resolve) => {
        resolvers.set(payload.emailId, resolve);
      });
    }
    if (channel === "mail:markRead") {
      readMarks.push(payload);
      return { success: true, data: { outcomes: [{ id: payload.emailId, status: "completed", generation: 1 }] } };
    }
    return { success: true, data: null };
  });

  const p1 = f.run(`loadReaderWindowSeed({ messageId: "msg-old", accountId: "acct-1" })`);
  await tick();
  const p2 = f.run(`loadReaderWindowSeed({ messageId: "msg-new", accountId: "acct-1" })`);
  await tick();

  // Resolve newer seed first, then older slow seed later.
  resolvers.get("msg-new")({
    success: true,
    data: {
      email: { id: "msg-new", accountId: "acct-1", bodyEpoch: 1, subject: "Fresh Subject", textBody: "Fresh body", unread: true },
      threadMessages: [],
    },
  });
  await p2;

  resolvers.get("msg-old")({
    success: true,
    data: {
      email: { id: "msg-old", accountId: "acct-1", bodyEpoch: 1, subject: "Stale Subject", textBody: "Stale body", unread: true },
      threadMessages: [],
    },
  });
  await p1;

  const openCalls = f.invoked.filter((c) => c.channel === "mail:openEmail");
  assert.equal(openCalls.length, 2);
  assert.equal(openCalls[0].payload.cancel?.surface, "message_body");
  assert.equal(openCalls[1].payload.cancel?.surface, "message_body");
  assert.ok(openCalls[1].payload.cancel.epoch > openCalls[0].payload.cancel.epoch);
  assert.ok(f.run(`window.morrowCancelClient.currentEpoch("message_body")`) >= 2);
  assert.equal(f.run("state.email?.id"), "msg-new");
  assert.equal(f.run("state.email?.subject"), "Fresh Subject");
  assert.ok(readMarks.every((m) => m.emailId !== "msg-old"), "Stale seed must never mark old message read");
});

test("loadRecipientSuggest uses keepEpoch on search surface and clears aria-busy on stale-token early exit", async (t) => {
  const f = createRendererFixture(t);
  f.run(fs.readFileSync(path.join(ROOT, "shared", "recipient-suggest.js"), "utf8").replace(/\r?\n/g, "\n"));
  const pendingSearch = [];
  const pendingSuggest = [];
  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:search" || channel === "mail:searchLocal") {
      return new Promise((resolve) => pendingSearch.push({ channel, payload, resolve }));
    }
    if (channel === "mail:suggestRecipients") {
      return new Promise((resolve, reject) => pendingSuggest.push({ payload, resolve, reject }));
    }
    return { success: true, data: null };
  });

  // Start a mailbox search via loadList (bumps search epoch to >= 1).
  f.run(`
    state.query = "invoice";
    state.searchScope = "folder";
  `);
  const searchPromise = f.run(`loadList(false, 0)`);
  await tick();
  assert.equal(pendingSearch.length, 1);
  const searchEpochBefore = f.run(`window.morrowCancelClient.currentEpoch("search")`);
  assert.ok(searchEpochBefore >= 1);

  // Trigger loadRecipientSuggest while mailbox search is in-flight: must NOT bump search epoch.
  const suggest1Promise = f.run(`(() => {
    const dlg = document.getElementById("compose");
    if (dlg && typeof dlg.showModal === "function") dlg.showModal();
    const input = document.getElementById("compose-to-entry");
    input.value = "ali";
    input.focus();
    input.setSelectionRange(3, 3);
    const snapshot = { value: input.value, range: recipientSuggestRange(input) };
    recipientSuggestInput = input;
    recipientSuggestSnapshot = snapshot;
    recipientSuggestGen += 1;
    const gen = recipientSuggestGen;
    return loadRecipientSuggest(input, snapshot, "ali", gen, "ali", recipientSuggestCacheEpoch);
  })()`);
  await tick();

  assert.equal(pendingSuggest.length, 1);
  assert.equal(pendingSuggest[0].payload.cancel?.surface, "search");
  assert.equal(pendingSuggest[0].payload.cancel?.epoch, searchEpochBefore);
  assert.equal(
    f.run(`window.morrowCancelClient.currentEpoch("search")`),
    searchEpochBefore,
    "loadRecipientSuggest must not bump search epoch and abort in-flight loadList"
  );
  assert.equal(f.document.getElementById("recipient-suggest")?.getAttribute("aria-busy"), "true");

  // Mailbox search finishes normally (was not aborted by suggest).
  pendingSearch[0].resolve({
    success: true,
    data: [{ id: "search-hit-1", accountId: "acct-1", folderId: "INBOX", subject: "Invoice #1" }],
  });
  await searchPromise;
  assert.equal(f.run("state.emails[0]?.id"), "search-hit-1");

  // Bump search epoch while suggest1 is still in-flight (same gen & snapshot): aria-busy must be cleared on early exit.
  f.run(`window.morrowCancelClient.bump("search")`);
  pendingSuggest[0].resolve({ success: true, data: { suggestions: [{ email: "alice@example.com", name: "Alice" }] } });
  await suggest1Promise;
  assert.equal(
    f.document.getElementById("recipient-suggest")?.getAttribute("aria-busy"),
    null,
    "aria-busy must be cleared when suggest exits early due to !suggestToken.isCurrent()"
  );

  // Also verify catch path clears aria-busy when suggestToken is no longer current.
  const suggest2Promise = f.run(`(() => {
    const input = document.getElementById("compose-to-entry");
    input.value = "bob";
    input.focus();
    input.setSelectionRange(3, 3);
    const snapshot = { value: input.value, range: recipientSuggestRange(input) };
    recipientSuggestInput = input;
    recipientSuggestSnapshot = snapshot;
    recipientSuggestGen += 1;
    const gen = recipientSuggestGen;
    return loadRecipientSuggest(input, snapshot, "bob", gen, "bob", recipientSuggestCacheEpoch);
  })()`);
  await tick();
  assert.equal(f.document.getElementById("recipient-suggest")?.getAttribute("aria-busy"), "true");
  f.run(`window.morrowCancelClient.bump("search")`);
  pendingSuggest[1].reject(new Error("aborted"));
  await suggest2Promise;
  assert.equal(
    f.document.getElementById("recipient-suggest")?.getAttribute("aria-busy"),
    null,
    "aria-busy must be cleared on catch early exit when !suggestToken.isCurrent()"
  );
});

test("Rapid folder/list switches drop stale epoch replies and attach list/search/sender_history CancelTokens", async (t) => {
  const f = createRendererFixture(t);
  const pendingLists = [];
  f.setInvokeHandler(async (channel, payload) => {
    if (channel === "mail:listFromCache") {
      return new Promise((resolve) => pendingLists.push({ payload, resolve }));
    }
    if (channel === "mail:searchSender") {
      return { success: true, data: { rows: [], accounts: [], exhausted: true, resume: null } };
    }
    if (channel === "mail:suggestRecipients") {
      return { success: true, data: { suggestions: [] } };
    }
    return { success: true, data: null };
  });

  const slowLoad = f.run(`loadList(false, 0)`);
  await tick();
  const fastLoad = f.run(`loadList(false, 200)`);
  await tick();

  assert.equal(pendingLists.length, 2);
  assert.equal(pendingLists[0].payload.cancel?.surface, "list");
  assert.equal(pendingLists[1].payload.cancel?.surface, "list");
  assert.ok(pendingLists[1].payload.cancel.epoch > pendingLists[0].payload.cancel.epoch);

  pendingLists[1].resolve({
    success: true,
    data: { emails: [{ id: "fresh-row", accountId: "acct-1", folderId: "INBOX", subject: "Fresh" }], total: 201, initialSyncDone: true },
  });
  await fastLoad;
  pendingLists[0].resolve({
    success: true,
    data: { emails: [{ id: "stale-row", accountId: "acct-1", folderId: "INBOX", subject: "Stale" }], total: 201, initialSyncDone: true },
  });
  await slowLoad;

  assert.equal(f.run("state.emails[0]?.id"), "fresh-row");

  await f.run(`openSenderHistory("alice@example.com")`);
  const senderCall = f.invoked.find((c) => c.channel === "mail:searchSender");
  assert.equal(senderCall?.payload?.cancel?.surface, "sender_history");
});

test("[P1-5] 8 undo/removal/actionGeneration Maps enforce FIFO bounds and clear cleanly", (t) => {
  const f = createRendererFixture(t);

  f.run(`
    const bulkMessages = [];
    const bulkPending = [];
    const bulkGenRows = [];
    for (let i = 0; i < 1200; i += 1) {
      const id = "m-" + i;
      bulkMessages.push({ id, accountId: i % 2 === 0 ? "acct-1" : "acct-2", subject: "Sub " + i });
      bulkPending.push({ id, actionId: "act-" + i, opId: "op-" + i, kind: "remove", status: "completed" });
      bulkGenRows.push({ id, generation: i + 1, phase: "completed" });
    }
    const epoch = beginRemovalRequest(bulkMessages, "archive", "Archive");
    rememberRemovalReceipt({ outcomes: bulkPending }, epoch, null);
    rememberActionGeneration(bulkGenRows, false);
  `);

  const sizes = f.run(`({
    undoEpochByOp: undoEpochByOp.size,
    removalEpochByAction: removalEpochByAction.size,
    removalEpochByMessage: removalEpochByMessage.size,
    actionGeneration: actionGeneration.size,
    settledActionGeneration: settledActionGeneration.size,
    removalSnapshotsByAction: removalSnapshotsByAction.size,
    removalSnapshotsByOp: removalSnapshotsByOp.size,
    undoSnapshots: undoSnapshots.size,
  })`);

  assert.equal(sizes.undoEpochByOp, 1024);
  assert.equal(sizes.removalEpochByAction, 1024);
  assert.equal(sizes.removalEpochByMessage, 1024);
  assert.equal(sizes.actionGeneration, 1024);
  assert.equal(sizes.settledActionGeneration, 1024);
  assert.equal(sizes.removalSnapshotsByAction, 256);
  assert.equal(sizes.removalSnapshotsByOp, 256);
  assert.equal(sizes.undoSnapshots, 256);

  // clearUndo clears per-action/per-op removal snapshot maps cleanly while undoSnapshots stays <= 256.
  f.run(`pendingRemovalMessages.clear(); clearUndo()`);
  assert.equal(f.run("removalSnapshotsByAction.size"), 0);
  assert.equal(f.run("removalSnapshotsByOp.size"), 0);
  assert.ok(f.run("undoSnapshots.size") <= 256);

  // Removing all accounts clears all 8 maps.
  f.run(`
    state.accounts = [];
    resetRemovedAccountUiState("acct-1");
  `);
  const afterClear = f.run(`({
    undoEpochByOp: undoEpochByOp.size,
    removalEpochByAction: removalEpochByAction.size,
    removalEpochByMessage: removalEpochByMessage.size,
    actionGeneration: actionGeneration.size,
    settledActionGeneration: settledActionGeneration.size,
    removalSnapshotsByAction: removalSnapshotsByAction.size,
    removalSnapshotsByOp: removalSnapshotsByOp.size,
    undoSnapshots: undoSnapshots.size,
  })`);
  for (const [name, size] of Object.entries(afterClear)) {
    assert.equal(size, 0, `${name} must be 0 after removing last account`);
  }
});
