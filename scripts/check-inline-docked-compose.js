// Regression checks for V25-W3-A (#8):
// Non-blocking Inline Reply & Docked Bottom-Right Compose (retaining detached pop-out window).
// Real renderer DOM + production renderer/app.js; synthetic IPC only, no live mail/AI/network.
// Run: node scripts/check-inline-docked-compose.js
"use strict";

const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");
const { renderer } = require("./check-ux-workflows");

const root = path.resolve(__dirname, "..");
const html = fs.readFileSync(path.join(root, "renderer/index.html"), "utf8").replace(/\r?\n/g, "\n");
const css = fs.readFileSync(path.join(root, "renderer/app.css"), "utf8").replace(/\r?\n/g, "\n");

function makeFixture(t, options = {}) {
  const url = options.composeWindow
    ? "https://fixture.invalid/renderer/index.html?role=compose"
    : "https://fixture.invalid/renderer/index.html";
  const dom = new JSDOM(html, { url, pretendToBeVisual: true });
  t.after(() => dom.window.close());
  const { window } = dom;
  const { document } = window;
  window.HTMLElement.prototype.scrollIntoView = () => {};
  window.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });

  const dialogStats = { show: 0, showModal: 0, close: 0, modalState: new WeakMap() };
  for (const dialog of document.querySelectorAll("dialog")) {
    dialog.show = function show() {
      dialogStats.show += 1;
      this.open = true;
      this.setAttribute("open", "");
      dialogStats.modalState.set(this, false);
    };
    dialog.showModal = function showModal() {
      dialogStats.showModal += 1;
      this.open = true;
      this.setAttribute("open", "");
      dialogStats.modalState.set(this, true);
    };
    dialog.close = function close() {
      dialogStats.close += 1;
      this.open = false;
      this.removeAttribute("open");
      dialogStats.modalState.set(this, false);
      this.dispatchEvent(new window.Event("close"));
    };
    const origMatches = dialog.matches.bind(dialog);
    dialog.matches = function matches(selector) {
      if (selector === ":modal") return dialogStats.modalState.get(this) === true;
      return origMatches(selector);
    };
  }

  const poppedOut = [];
  const ipcCalls = [];
  window.morrow = {
    on() { return () => {}; },
    async openComposeWindow(seed) {
      poppedOut.push(JSON.parse(JSON.stringify(seed)));
      return { ok: true };
    },
    async invoke() {
      throw new Error("Real IPC forbidden");
    },
  };
  window.morrowFeaturesCatalog = require("../renderer/features-catalog");

  const ui = renderer({
    window,
    document,
    URLSearchParams: window.URLSearchParams,
    requestAnimationFrame: () => 0,
  });
  const msg1 = {
    id: "msg-1",
    accountId: "acc-1",
    folderId: "inbox",
    threadId: "th-1",
    bodyEpoch: 1,
    bodyComplete: true,
    hasBody: true,
    from: "Alice <alice@fixture.invalid>",
    to: ["me@fixture.invalid"],
    cc: ["bob@fixture.invalid"],
    subject: "Quarterly plan",
    date: "2027-01-02T09:00:00Z",
    textBody: "Please share your updated timeline for Q1.",
    htmlBody: "",
  };
  const msg2 = {
    id: "msg-2",
    accountId: "acc-1",
    folderId: "inbox",
    threadId: "th-2",
    bodyEpoch: 1,
    bodyComplete: true,
    hasBody: true,
    from: "Carol <carol@fixture.invalid>",
    to: ["me@fixture.invalid"],
    subject: "Design notes",
    date: "2027-01-02T10:00:00Z",
    textBody: "Updated mockups attached for review.",
    htmlBody: "",
  };
  ui.context.fixtureMsg1 = msg1;
  ui.context.fixtureMsg2 = msg2;
  ui.context.recordIpc = (channel, payload) => {
    ipcCalls.push({ channel, payload: payload ? JSON.parse(JSON.stringify(payload)) : {} });
  };
  ui.run(`
    state.accounts = [{
      id: "acc-1",
      email: "me@fixture.invalid",
      name: "Me",
      platform: "imap",
      bodyEpoch: 1,
      folders: {
        primary: [
          { id: "inbox", name: "Inbox", wellKnownName: "inbox", syncs: true },
          { id: "sent", name: "Sent", wellKnownName: "sentitems", syncs: true },
        ],
        more: [],
      },
    }];
    state.accountId = "acc-1";
    state.folderId = "inbox";
    state.view = "mail";
    state.emails = [fixtureMsg1, fixtureMsg2];
    state.email = fixtureMsg1;
    state.prefs.images = false;
    state.prefs.undoSend = 30;
    state.prefs.aiWriteAutoOpenOnReply = false;
    state.prefs.alwaysPreviewSend = false;
    call = async (channel, payload) => {
      recordIpc(channel, payload);
      if (channel === "mail:getComposeContext") {
        return {
          fromAddress: "me@fixture.invalid",
          fromDisplayName: "Me Example",
          selfAddresses: ["me@fixture.invalid"],
          sendAs: [{ email: "me@fixture.invalid", displayName: "Me Example" }],
          defaultCc: [],
          defaultBcc: [],
          settings: { ccByDomain: {}, bccByDomain: {}, accounts: {} },
        };
      }
      if (channel === "mail:listSignatures") return { signatures: [], defaultSignaturePerAccount: {} };
      if (channel === "mail:listThreadMessages") return [];
      if (channel === "mail:upsertDraft") return { emailId: "draft-42", draftRevision: "rev-2", remoteSaved: true };
      if (channel === "mail:openEmail") {
        const found = [fixtureMsg1, fixtureMsg2].find((m) => m.id === payload.emailId) || fixtureMsg2;
        return { email: found, thread: [] };
      }
      if (channel === "mail:scheduleSend") return { id: "outbox-1", sendAt: new Date(Date.now() + 30000).toISOString() };
      if (channel === "mail:listScheduled") return [];
      if (channel === "mail:listEmails") return { emails: [fixtureMsg1, fixtureMsg2], total: 2 };
      if (channel === "nativeAgent:home:replyTarget") return null;
      return {};
    };
    showComposeSuggestions = async () => {};
    loadList = async () => {};
    loadScheduled = async () => {};
    loadSnoozed = async () => {};
    loadCalendar = async () => {};
    loadAgent = async () => {};
    wire();
    renderReader(false);
  `);
  return {
    window,
    document,
    ui,
    dialogStats,
    poppedOut,
    ipcCalls,
    get: (id) => document.getElementById(id),
  };
}

test("HTML & CSS contracts: 4 WCAG AA controls, docked/inline/modal/minimized rules, zero inline style", () => {
  const headMatch = html.match(/<div class="compose-head">[\s\S]*?<p id="compose-note"/);
  assert.ok(headMatch, "compose-head block exists");
  assert.doesNotMatch(headMatch[0], /\sstyle=/, "compose-head must contain zero inline style attributes");
  for (const id of ["compose-minimize", "compose-expand", "compose-popout", "compose-head-close"]) {
    assert.ok(headMatch[0].includes(`id="${id}"`), `compose header contains #${id}`);
  }
  assert.match(css, /\.compose-win-btn\s*\{[^}]*min-width:\s*28px;[^}]*min-height:\s*28px;/s, "compose header controls satisfy >=24x24 WCAG 2.2 AA target size");
  assert.match(css, /data-compose-mode="docked"/, "docked compose CSS rule exists");
  assert.match(css, /data-compose-minimized="true"[\s\S]*?height:\s*40px;/, "minimized 40px bar CSS rule exists");
  assert.match(css, /data-compose-mode="inline"/, "inline reply CSS rule exists");
  assert.match(css, /data-compose-mode="modal"/, "centered modal compose CSS rule exists");
  assert.match(css, /html\[data-window="compose"\]\s+\.compose-window-controls\s*\{\s*display:\s*none;\s*\}/, "detached window hides main-window compose controls");
  assert.match(css, /html\[data-macos-titlebar="inset"\]:not\(\[data-macos-fullscreen="1"\]\):not\(\[data-window="compose"\]\)\s+#compose\[open\]\[data-compose-mode="docked"\]:not\(\[data-compose-minimized="true"\]\)/, "macOS inset titlebar clearance applied to docked compose without overriding minimized 40px height");
  assert.match(css, /#reader\s*>\s*button\.ghost,\s*#reader\s*>\s*:not\(#compose\)\s+button\.ghost,/, "#reader ghost button rule excludes inline #compose");
  assert.match(css, /#reader\s*>\s*button\.ghost:hover,\s*#reader\s*>\s*:not\(#compose\)\s+button\.ghost:hover,/, "#reader ghost button hover rule excludes inline #compose");
  assert.doesNotMatch(css, /#reader\s+h2\s*\{/, "#reader h2 rule must be scoped to direct child #reader > h2");
  assert.match(css, /#reader\s*>\s*h2\s*\{/, "#reader > h2 rule exists");
  assert.match(css, /#compose\[open\]\[data-compose-mode="docked"\]\s*\{[^}]*z-index:\s*25;/s, "docked compose z-index stays at 25 below #notice (30) and .organize-menu (40)");
});

test("New Mail defaults to non-blocking Docked Compose with Minimize, Expand/Center, and Restore", async (t) => {
  const f = makeFixture(t);
  const compose = f.get("compose");

  await f.ui.run("presentCompose(newMailSeed())");
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "docked");
  assert.equal(compose.dataset.composeMinimized, "false");
  assert.equal(f.dialogStats.show, 1, "docked compose opens via non-modal dialog.show()");
  assert.equal(f.dialogStats.showModal, 0, "docked compose must not call showModal()");
  assert.equal(f.poppedOut.length, 0, "New Mail in main window does not immediately pop out a separate OS window");
  assert.equal(f.get("reader").contains(compose), false);

  f.get("compose-to").value = "team@fixture.invalid";
  f.get("compose-subject").value = "Status update";
  f.get("compose-body").value = "Drafting while browsing mail.";
  f.ui.run(`paintComposeEditor("Drafting while browsing mail."); syncComposePlainFromEditor();`);
  await f.ui.run("saveDraft()");
  assert.equal(f.ui.run("state.draftId"), "draft-42");

  // Minimize to 40px bar
  f.get("compose-minimize").click();
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "docked");
  assert.equal(compose.dataset.composeMinimized, "true");
  assert.equal(f.get("compose-minimize").getAttribute("aria-pressed"), "true");
  assert.equal(f.get("compose-minimize").getAttribute("aria-label"), "Restore compose");
  assert.equal(f.get("compose-body").value, "Drafting while browsing mail.");
  assert.equal(f.ui.run("state.draftId"), "draft-42");

  // Click title bar while minimized restores docked sheet
  f.get("compose-title").click();
  assert.equal(compose.dataset.composeMinimized, "false");
  assert.equal(f.get("compose-minimize").getAttribute("aria-pressed"), "false");

  // Expand to centered modal sheet and toggle back to docked without losing state
  f.get("compose-expand").click();
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "modal");
  assert.equal(f.dialogStats.showModal, 1, "Expand switches to modal presentation");
  assert.equal(f.get("compose-expand").getAttribute("aria-pressed"), "true");
  assert.equal(f.get("compose-to").value, "team@fixture.invalid");
  assert.equal(f.get("compose-body").value, "Drafting while browsing mail.");
  assert.equal(f.ui.run("state.draftId"), "draft-42");

  f.get("compose-expand").click();
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "docked");
  assert.equal(f.get("compose-expand").getAttribute("aria-pressed"), "false");
  assert.equal(f.get("compose-body").value, "Drafting while browsing mail.");
  assert.equal(f.ui.run("state.draftId"), "draft-42");
});

test("Inline Reply mounts inside #reader, survives same-email re-render, and auto-floats to docked on navigation", async (t) => {
  const f = makeFixture(t);
  const compose = f.get("compose");
  const reader = f.get("reader");

  await f.ui.run(`openReaderCompose("reply")`);
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "inline");
  assert.equal(reader.contains(compose), true, "Reply mounts inline inside #reader");
  assert.equal(f.dialogStats.show, 1, "inline reply uses non-modal dialog.show()");
  assert.equal(f.dialogStats.showModal, 0, "inline reply must not block #reader with showModal()");
  assert.equal(f.ui.run("state.composeInlineTarget.emailId"), "msg-1");

  f.ui.run(`
    $("compose-body").value = "Here is my inline response.";
    paintComposeEditor("Here is my inline response.");
    syncComposePlainFromEditor();
    state.composeAttachments = [{ id: "att-1", storageUrl: "local:att-1", filename: "q1-plan.pdf", size: 2048 }];
  `);
  await f.ui.run("saveDraft()");
  assert.equal(f.ui.run("state.draftId"), "draft-42");

  // Re-rendering the same message keeps inline compose mounted inside #reader
  f.ui.run(`state.email.isStarred = true; renderReader(false);`);
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "inline");
  assert.equal(reader.contains(compose), true, "same-message re-render preserves inline mount");
  assert.equal(f.get("compose-body").value, "Here is my inline response.");
  assert.equal(f.ui.run("state.draftId"), "draft-42");

  // Opening another message automatically floats inline reply to bottom-right Docked Compose
  await f.ui.run(`openMessage("msg-2", false)`);
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "docked", "switching emails auto-floats inline reply to docked");
  assert.equal(reader.contains(compose), false, "floated compose detaches cleanly from #reader");
  assert.equal(f.document.body.contains(compose), true, "floated compose returns to document.body");
  assert.equal(f.get("compose-body").value, "Here is my inline response.");
  assert.equal(f.get("compose-to").value, "Alice <alice@fixture.invalid>");
  assert.equal(f.ui.run("state.draftId"), "draft-42");
  assert.equal(f.ui.run("state.composeAttachments.length"), 1);

  // Re-mount inline on msg-2 and verify folder switch + view switch also auto-float cleanly
  f.ui.run(`setComposeMode("inline")`);
  assert.equal(compose.dataset.composeMode, "inline");
  assert.equal(reader.contains(compose), true);

  await f.ui.run(`selectFolder("acc-1", "sent")`);
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "docked", "switching folder auto-floats inline compose to docked");
  assert.equal(f.get("compose-body").value, "Here is my inline response.");
  assert.equal(f.ui.run("state.draftId"), "draft-42");

  // Switch primary view (Mail -> Calendar) while inline also floats cleanly
  f.ui.run(`state.email = fixtureMsg1; renderReader(false); setComposeMode("inline");`);
  assert.equal(compose.dataset.composeMode, "inline");
  f.ui.run(`showCalendar()`);
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "docked", "switching away from Mail auto-floats inline compose to docked");
  assert.equal(f.get("compose-body").value, "Here is my inline response.");
});

test("Pop-out transfers full draft seed (recipients, body, attachments, From, draftId) with zero duplicate drafts", async (t) => {
  const f = makeFixture(t);
  const compose = f.get("compose");

  await f.ui.run(`openReaderCompose("all")`);
  f.ui.run(`
    $("compose-to").value = "Alice <alice@fixture.invalid>";
    $("compose-cc").value = "bob@fixture.invalid";
    $("compose-bcc").value = "audit@fixture.invalid";
    $("compose-subject").value = "Re: Quarterly plan";
    $("compose-body").value = "Moving this reply to a separate window.";
    paintComposeEditor("Moving this reply to a separate window.");
    syncComposePlainFromEditor();
    state.composeAttachments = [{ id: "att-9", storageUrl: "local:att-9", filename: "budget.pdf", size: 4096 }];
    state.draftId = "draft-99";
    state.draftRevision = "rev-9";
  `);

  const upsertCountBefore = f.ipcCalls.filter((c) => c.channel === "mail:upsertDraft").length;
  const ok = await f.ui.run("popOutComposeToWindow()");
  assert.equal(ok, true);
  assert.equal(compose.open, false, "main-window compose closes after successful pop-out");
  assert.equal(f.get("compose-close-review").open, false, "pop-out does not prompt unsaved-changes dialog");
  assert.equal(f.ipcCalls.filter((c) => c.channel === "mail:upsertDraft").length, upsertCountBefore, "pop-out creates zero duplicate drafts");
  assert.equal(f.poppedOut.length, 1);

  const seed = f.poppedOut[0];
  assert.equal(seed.accountId, "acc-1");
  assert.equal(seed.fromAddress, "me@fixture.invalid");
  assert.equal(seed.fromDisplayName, "Me Example");
  assert.equal(seed.to, "Alice <alice@fixture.invalid>");
  assert.equal(seed.cc, "bob@fixture.invalid");
  assert.equal(seed.bcc, "audit@fixture.invalid");
  assert.equal(seed.subject, "Re: Quarterly plan");
  assert.match(seed.body, /Moving this reply to a separate window/);
  assert.equal(seed.draftId, "draft-99");
  assert.equal(seed.draftRevision, "rev-9");
  assert.equal(seed.attachments.length, 1);
  assert.equal(seed.attachments[0].filename, "budget.pdf");
  assert.equal(seed.recoveredSnapshot, true);
  assert.equal(seed.preserveDraftWording, true);
  assert.equal(seed.popOut, true);
});

test("Standalone ?role=compose window mode and botDraftReview modal preview guard stay intact", async (t) => {
  const standalone = makeFixture(t, { composeWindow: true });
  await standalone.ui.run(`openCompose({ kind: "new", accountId: "acc-1", to: "a@fixture.invalid", subject: "Window test", body: "Hello" })`);
  assert.equal(standalone.ui.run("isComposeWindow()"), true);
  assert.equal(standalone.get("compose").dataset.composeMode, "window");
  assert.equal(standalone.get("compose-window-controls").hidden, true);
  assert.equal(standalone.dialogStats.showModal, 1, "standalone compose window keeps modal full-window surface");

  const main = makeFixture(t);
  await main.ui.run(`openCompose({
    kind: "new",
    accountId: "acc-1",
    to: "recipient@fixture.invalid",
    subject: "Bot proposal",
    body: "Draft prepared by bot.",
    botDraft: { proposalId: "prop-1" },
  })`);
  assert.equal(main.get("compose").dataset.composeMode, "docked");
  assert.ok(main.ui.run("state.botDraftReview !== null"));
  await main.ui.run("submitComposeSend()");
  assert.equal(main.get("compose-preview").open, true, "botDraftReview MUST always force modal #compose-preview");
  assert.equal(main.ipcCalls.filter((c) => c.channel === "mail:scheduleSend" || c.channel === "mail:send").length, 0);
});

test("Pop-out preserves unsaved dirty state for edited draftId and bodyless To/Subject drafts (plus references & schedule zone)", async (t) => {
  // Case A: Existing draftId edited after save -> popOutDirty=true -> standalone close prompts dirty review
  const mainA = makeFixture(t);
  await mainA.ui.run(`openReaderCompose("reply")`);
  mainA.ui.run(`
    state.composeMeta.references = ["<ref-1@fixture.invalid>", "<ref-2@fixture.invalid>"];
    $("compose-body").value = "Saved draft body.";
    paintComposeEditor("Saved draft body.");
    syncComposePlainFromEditor();
  `);
  await mainA.ui.run("saveDraft()");
  assert.equal(mainA.ui.run("state.draftId"), "draft-42");
  // Now make unsaved edit after saveDraft() + set schedule zone/offset
  mainA.ui.run(`
    $("compose-body").value = "Saved draft body plus unsaved edit.";
    paintComposeEditor("Saved draft body plus unsaved edit.");
    syncComposePlainFromEditor();
    $("schedule-preset").value = "custom";
    $("schedule-at").value = "2027-01-03T10:30";
    $("schedule-zone").value = "Asia/Hong_Kong";
    const opt = document.createElement("option");
    opt.value = "1798943400000";
    opt.textContent = "HKT";
    $("schedule-offset").appendChild(opt);
    $("schedule-offset").value = "1798943400000";
  `);
  assert.equal(await mainA.ui.run("popOutComposeToWindow()"), true);
  const seedA = mainA.poppedOut[0];
  assert.equal(seedA.draftId, "draft-42");
  assert.equal(seedA.popOutDirty, true, "edited saved draft must mark popOutDirty=true");
  assert.deepEqual(seedA.references, ["<ref-1@fixture.invalid>", "<ref-2@fixture.invalid>"]);
  assert.equal(seedA.scheduleZone, "Asia/Hong_Kong");
  assert.equal(seedA.scheduleOffset, "1798943400000");

  const winA = makeFixture(t, { composeWindow: true });
  winA.ui.context.popOutSeedA = seedA;
  await winA.ui.run("openCompose(popOutSeedA)");
  assert.equal(winA.ui.run("state.composeBaseline"), "", "popOutDirty keeps empty baseline for existing draftId");
  assert.equal(winA.ui.run("composeSnapshot() !== state.composeBaseline"), true, "popped-out edited draft is dirty");
  assert.deepEqual(Array.from(winA.ui.run("state.composeMeta.references")), ["<ref-1@fixture.invalid>", "<ref-2@fixture.invalid>"]);
  assert.equal(winA.get("schedule-zone").value, "Asia/Hong_Kong");
  const closeTaskA = winA.ui.run("requestComposeClose()");
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(winA.get("compose-close-review").open, true, "closing popped-out dirty draft prompts unsaved review");
  winA.get("draft-close-keep").click();
  assert.equal(await closeTaskA, false);

  // Case B: Unsaved new mail with empty body and only To/Subject filled -> popOutDirty=true -> dirty in standalone window
  const mainB = makeFixture(t);
  await mainB.ui.run("presentCompose(newMailSeed())");
  mainB.ui.run(`
    $("compose-to").value = "solo@fixture.invalid";
    $("compose-subject").value = "Subject without body";
  `);
  assert.equal(await mainB.ui.run("popOutComposeToWindow()"), true);
  const seedB = mainB.poppedOut[0];
  assert.equal(seedB.draftId, undefined);
  assert.equal(seedB.body, "");
  assert.equal(seedB.popOutDirty, true, "bodyless To/Subject edit must mark popOutDirty=true");

  const winB = makeFixture(t, { composeWindow: true });
  winB.ui.context.popOutSeedB = seedB;
  await winB.ui.run("openCompose(popOutSeedB)");
  assert.equal(winB.ui.run("state.composeBaseline"), "", "popOutDirty keeps empty baseline for bodyless To/Subject draft");
  assert.equal(winB.ui.run("composeSnapshot() !== state.composeBaseline"), true, "popped-out bodyless draft is dirty");
  const closeTaskB = winB.ui.run("requestComposeClose()");
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(winB.get("compose-close-review").open, true, "closing popped-out bodyless dirty draft prompts unsaved review");
  winB.get("draft-close-keep").click();
  assert.equal(await closeTaskB, false);
});

test("Inline compose survives paintReaderPending() and showReaderOpenError() by floating to docked", async (t) => {
  const f = makeFixture(t);
  const compose = f.get("compose");
  const reader = f.get("reader");

  await f.ui.run(`openReaderCompose("reply")`);
  assert.equal(compose.dataset.composeMode, "inline");
  assert.equal(reader.contains(compose), true);
  f.ui.run(`
    $("compose-body").value = "Do not evaporate on pending.";
    paintComposeEditor("Do not evaporate on pending.");
    syncComposePlainFromEditor();
  `);

  f.ui.run(`paintReaderPending(fixtureMsg2)`);
  assert.equal(compose.isConnected, true, "#compose remains connected after paintReaderPending()");
  assert.equal(compose.open, true, "#compose stays open after paintReaderPending()");
  assert.equal(compose.dataset.composeMode, "docked", "inline compose floats to docked before paintReaderPending()");
  assert.equal(reader.contains(compose), false);
  assert.equal(f.get("compose-body").value, "Do not evaporate on pending.");

  // Re-mount inline on msg-1 and trigger showReaderOpenError()
  f.ui.run(`state.email = fixtureMsg1; renderReader(false); setComposeMode("inline");`);
  assert.equal(compose.dataset.composeMode, "inline");
  assert.equal(reader.contains(compose), true);
  f.ui.run(`
    $("compose-body").value = "Do not evaporate on open error.";
    paintComposeEditor("Do not evaporate on open error.");
    syncComposePlainFromEditor();
  `);

  f.ui.run(`showReaderOpenError("Temporary read error", "msg-1", "acc-1")`);
  assert.equal(compose.isConnected, true, "#compose remains connected after showReaderOpenError()");
  assert.equal(compose.open, true, "#compose stays open after showReaderOpenError()");
  assert.equal(compose.dataset.composeMode, "docked", "inline compose floats to docked before showReaderOpenError()");
  assert.equal(reader.contains(compose), false);
  assert.equal(f.get("compose-body").value, "Do not evaporate on open error.");

  // Closed compose parked inside #reader is restored home instead of orphaned
  compose.close();
  reader.appendChild(compose);
  assert.equal(reader.contains(compose), true);
  f.ui.run(`paintReaderPending(fixtureMsg2)`);
  assert.equal(compose.isConnected, true, "closed #compose parked in #reader is restored home before replaceChildren");
  assert.equal(reader.contains(compose), false);
  assert.equal(f.document.body.contains(compose), true);
});

test("Presentation mode switching suppresses synchronous close teardown side effects", async (t) => {
  const f = makeFixture(t);
  const compose = f.get("compose");

  await f.ui.run("presentCompose(newMailSeed())");
  assert.equal(compose.dataset.composeMode, "docked");

  // Arm auxiliary compose panels/state that the real close listener tears down
  f.ui.run(`
    state.composeTeardownCounters = { ai: 0, scope: 0, stopDraft: 0, inbox: 0 };
    const origCloseAi = closeComposeAi;
    closeComposeAi = (...args) => { state.composeTeardownCounters.ai += 1; return origCloseAi(...args); };
    const origCloseScope = closeComposeReplyScopePreview;
    closeComposeReplyScopePreview = (...args) => { state.composeTeardownCounters.scope += 1; return origCloseScope(...args); };
    const origStopDraft = stopDraftWrite;
    stopDraftWrite = (...args) => { state.composeTeardownCounters.stopDraft += 1; return origStopDraft(...args); };
    const origCloseInbox = closeComposeInboxPicker;
    closeComposeInboxPicker = (...args) => { state.composeTeardownCounters.inbox += 1; return origCloseInbox(...args); };
    state.composeInboxPicker = { selected: new Set(), cursors: [] };
  `);

  // Switch docked -> modal -> docked (triggers synchronous dialog.close() in JSDOM)
  f.get("compose-expand").click();
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "modal");
  assert.deepEqual(JSON.parse(f.ui.run("JSON.stringify(state.composeTeardownCounters)")), { ai: 0, scope: 0, stopDraft: 0, inbox: 0 }, "docked -> modal must not run close teardown");
  assert.ok(f.ui.run("state.composeInboxPicker"), "docked -> modal preserves composeInboxPicker");

  f.get("compose-expand").click();
  assert.equal(compose.open, true);
  assert.equal(compose.dataset.composeMode, "docked");
  assert.deepEqual(JSON.parse(f.ui.run("JSON.stringify(state.composeTeardownCounters)")), { ai: 0, scope: 0, stopDraft: 0, inbox: 0 }, "modal -> docked must not run close teardown");
  assert.ok(f.ui.run("state.composeInboxPicker"), "modal -> docked preserves composeInboxPicker");

  // Verify a genuine close still runs teardown normally
  compose.close();
  assert.equal(compose.open, false);
  const afterRealClose = JSON.parse(f.ui.run("JSON.stringify(state.composeTeardownCounters)"));
  assert.equal(afterRealClose.ai, 1, "genuine close still calls closeComposeAi");
  assert.equal(afterRealClose.scope, 1, "genuine close still calls closeComposeReplyScopePreview");
  assert.equal(afterRealClose.stopDraft, 1, "genuine close still calls stopDraftWrite");
  assert.equal(afterRealClose.inbox, 1, "genuine close still calls closeComposeInboxPicker");
});
