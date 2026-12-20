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
  win.morrowDisplayFormat = require(path.join(root, "shared", "display-format"));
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

function testBug1DryRunPeekAccountId() {
  const h = bootHarness();
  try {
    h.run(`
      globalThis.__peekCalls = [];
      peekMessage = async (id, full, scopedAccountId = "") => {
        globalThis.__peekCalls.push({ id, full, scopedAccountId });
      };
      const container = document.createElement("div");
      container.id = "dry-run-preview-fixture";
      document.body.appendChild(container);
      paintDryRunPreview(container, {
        skillName: "Inbox Triage",
        scannedCount: 2,
        matched: [
          { messageId: "m-101", accountId: "acc-secondary", subject: "Multi-account", from: "a@example.test", actions: [] },
          { messageId: "m-102", subject: "No accountId", from: "b@example.test", actions: [] },
        ],
        skipped: [],
      });
      for (const btn of container.querySelectorAll("button")) btn.click();
    `);
    const calls = JSON.parse(h.run(`JSON.stringify(globalThis.__peekCalls)`));
    assert.deepEqual(calls, [
      { id: "m-101", full: false, scopedAccountId: "acc-secondary" },
      { id: "m-102", full: false, scopedAccountId: "" },
    ], "dry-run Peek must pass item.accountId (or empty string when absent)");
  } finally {
    h.dom.window.close();
  }
}

function testBug2SenderKeepLatestGuardAndTieBreak() {
  const h = bootHarness();
  try {
    h.run(`
      state.accounts = [{ id: "a1", email: "me@a.test", platform: "imap", bodyEpoch: 1, folders: [{ id: "INBOX", name: "Inbox" }] }];
      state.accountId = "a1";
      state.folderId = "INBOX";
      state.senderFilter = "alerts@service.example";
      state.emails = [
        { id: "9", accountId: "a1", folderId: "INBOX", subject: "Nine", from: "alerts@service.example", listSortTs: 1000 },
        { id: "10", accountId: "a1", folderId: "INBOX", subject: "Ten", from: "alerts@service.example", listSortTs: 1000 },
      ];
      state.selectedIds = [];
    `);

    const btn = h.doc.getElementById("sender-keep-latest");
    const label = h.doc.getElementById("sender-filter-label");

    // Paginated + non-date-desc first-page views must disable Keep latest 1 and clear selection if invoked directly.
    for (const cfg of [
      { total: 10, offset: 0, sortBy: "date", sortDirection: "asc", name: "paginated date asc" },
      { total: 10, offset: 0, sortBy: "subject", sortDirection: "desc", name: "paginated subject desc" },
      { total: 10, offset: 2, sortBy: "date", sortDirection: "desc", name: "paginated page 2 date desc" },
    ]) {
      h.run(`
        state.listTotal = ${cfg.total};
        state.listOffset = ${cfg.offset};
        state.listSort = { sortBy: ${JSON.stringify(cfg.sortBy)}, sortDirection: ${JSON.stringify(cfg.sortDirection)} };
        state.selectedIds = ["9"];
        paintSenderFilterBar(state.emails);
      `);
      assert.equal(btn.disabled, true, `${cfg.name} must disable Keep latest 1`);
      assert.ok(btn.title.length > 0, `${cfg.name} must set button title hint`);
      assert.match(label.textContent, /page 1 sorted by Date/i, `${cfg.name} must display clear hint in label`);
      h.run(`selectSenderKeepLatest()`);
      assert.deepEqual(JSON.parse(h.run(`JSON.stringify(state.selectedIds)`)), [], `${cfg.name} direct call must not select rows`);
    }

    // Paginated page 1 sorted by Date DESC stays enabled and uses numeric tie-break ("10" beats "9").
    h.run(`
      state.listTotal = 10;
      state.listOffset = 0;
      state.listSort = { sortBy: "date", sortDirection: "desc" };
      paintSenderFilterBar(state.emails);
    `);
    assert.equal(btn.disabled, false, "paginated page 1 date desc must keep Keep latest 1 enabled");
    assert.equal(btn.title, "", "enabled button must not carry stale disabled title");
    h.run(`selectSenderKeepLatest()`);
    assert.deepEqual(
      JSON.parse(h.run(`JSON.stringify(state.selectedIds)`)),
      ["9"],
      'tie-break must keep "10" and select "9" for removal'
    );

    // Non-paginated date ASC remains enabled (matches check-sender-bulk-clean.js).
    h.run(`
      state.listTotal = 2;
      state.listOffset = 0;
      state.listSort = { sortBy: "date", sortDirection: "asc" };
      paintSenderFilterBar(state.emails);
    `);
    assert.equal(btn.disabled, false, "non-paginated date asc must stay enabled");

    // Non-numeric IDs fall back deterministically ("b" beats "a").
    h.run(`
      state.emails = [
        { id: "a", accountId: "a1", folderId: "INBOX", subject: "A", from: "alerts@service.example", listSortTs: 1000 },
        { id: "b", accountId: "a1", folderId: "INBOX", subject: "B", from: "alerts@service.example", listSortTs: 1000 },
      ];
      selectSenderKeepLatest();
    `);
    assert.deepEqual(
      JSON.parse(h.run(`JSON.stringify(state.selectedIds)`)),
      ["a"],
      'non-numeric tie-break must keep "b" and select "a"'
    );
  } finally {
    h.dom.window.close();
  }
}

async function testBug3AgentHistoryGenerationGuard() {
  const h = bootHarness();
  try {
    h.run(`
      state.view = "agent";
      $("agent-panel").hidden = false;
      agentPaintPayload = { runs: [], proposals: [] };
      globalThis.__deferred = [];
      call = (channel) => {
        if (channel === "nativeAgent:history") {
          return new Promise((resolve) => globalThis.__deferred.push(resolve));
        }
        if (channel === "nativeAgent:home:todosCached") {
          return Promise.resolve({ sections: [], runs: [], proposals: [] });
        }
        if (channel === "nativeAgent:chatHistory") {
          return Promise.resolve({ turns: [] });
        }
        return Promise.resolve({});
      };
    `);

    const p1 = h.run(`refreshAgentHistory()`);
    const p2 = h.run(`refreshAgentHistory()`);
    h.run(`globalThis.__deferred[1]({ runs: [{ id: "run-new", name: "New", status: "completed" }], proposals: [{ id: "prop-new", runId: "run-new", subject: "Fresh", labelName: "Work", status: "pending" }] })`);
    await p2;
    h.run(`globalThis.__deferred[0]({ runs: [{ id: "run-old", name: "Old", status: "completed" }], proposals: [{ id: "prop-old", runId: "run-old", subject: "Stale", labelName: "Work", status: "pending" }] })`);
    await p1;

    const afterRace = JSON.parse(h.run(`JSON.stringify({
      runs: latestAgentRuns.map(r => r.id),
      proposals: latestAgentProposals.map(p => p.id),
      payloadProposals: agentPaintPayload.proposals.map(p => p.id),
    })`));
    assert.deepEqual(afterRace, {
      runs: ["run-new"],
      proposals: ["prop-new"],
      payloadProposals: ["prop-new"],
    }, "late refreshAgentHistory response must not overwrite newer state");

    // In-flight refreshAgentHistory started before a mutation (confirm/dismiss -> paintAgentHistory) must be ignored.
    const p3 = h.run(`refreshAgentHistory()`);
    h.run(`paintAgentHistory({ runs: [{ id: "run-after", name: "After", status: "completed" }], proposals: [{ id: "prop-new", runId: "run-after", subject: "Fresh", labelName: "Work", status: "confirmed" }] })`);
    h.run(`globalThis.__deferred[2]({ runs: [{ id: "run-stale", name: "Stale", status: "completed" }], proposals: [{ id: "prop-new", runId: "run-stale", subject: "Fresh", labelName: "Work", status: "pending" }] })`);
    await p3;
    const afterMutation = JSON.parse(h.run(`JSON.stringify({
      runs: latestAgentRuns.map(r => r.id),
      status: latestAgentProposals[0]?.status,
    })`));
    assert.deepEqual(afterMutation, {
      runs: ["run-after"],
      status: "confirmed",
    }, "stale refreshAgentHistory must not resurrect confirmed proposal");

    // In-flight loadAgent started before paintAgentHistory mutation must keep mutated runs/proposals.
    const pLoad = h.run(`loadAgent({ overlay: false })`);
    h.run(`paintAgentHistory({ runs: [{ id: "run-dismissed", name: "Dismissed", status: "completed" }], proposals: [{ id: "prop-new", runId: "run-dismissed", subject: "Fresh", labelName: "Work", status: "dismissed" }] })`);
    h.run(`globalThis.__deferred[3]({ runs: [{ id: "run-old-load", name: "OldLoad", status: "completed" }], proposals: [{ id: "prop-new", runId: "run-old-load", subject: "Fresh", labelName: "Work", status: "pending" }] })`);
    await pLoad;
    const afterLoadRace = JSON.parse(h.run(`JSON.stringify({
      runs: latestAgentRuns.map(r => r.id),
      status: latestAgentProposals[0]?.status,
    })`));
    assert.deepEqual(afterLoadRace, {
      runs: ["run-dismissed"],
      status: "dismissed",
    }, "stale loadAgent history must not resurrect dismissed proposal");

    // (a) Second loadAgent({ overlay: false }) after agentLoaded === true must still apply fresh runs/proposals.
    h.run(`agentLoaded = true;`);
    const pSecondLoad = h.run(`loadAgent({ overlay: false })`);
    h.run(`globalThis.__deferred[4]({ runs: [{ id: "run-second", name: "Second", status: "completed" }], proposals: [{ id: "prop-second", runId: "run-second", subject: "Second", labelName: "Work", status: "pending" }] })`);
    await pSecondLoad;
    const afterSecondLoad = JSON.parse(h.run(`JSON.stringify({
      runs: latestAgentRuns.map(r => r.id),
      proposals: latestAgentProposals.map(p => p.id),
    })`));
    assert.deepEqual(afterSecondLoad, {
      runs: ["run-second"],
      proposals: ["prop-second"],
    }, "second loadAgent({ overlay: false }) must apply new runs/proposals after cached repaint");

    // (b) Pure UI repaint via paintAgent(agentPaintPayload, "") during refreshAgentHistory() must not drop the new response.
    const pRepaint = h.run(`refreshAgentHistory()`);
    h.run(`paintAgent(agentPaintPayload, "")`);
    h.run(`globalThis.__deferred[5]({ runs: [{ id: "run-after-repaint", name: "AfterRepaint", status: "completed" }], proposals: [{ id: "prop-after-repaint", runId: "run-after-repaint", subject: "Kept", labelName: "Work", status: "pending" }] })`);
    await pRepaint;
    const afterRepaint = JSON.parse(h.run(`JSON.stringify({
      runs: latestAgentRuns.map(r => r.id),
      proposals: latestAgentProposals.map(p => p.id),
    })`));
    assert.deepEqual(afterRepaint, {
      runs: ["run-after-repaint"],
      proposals: ["prop-after-repaint"],
    }, "pure UI repaint with agentPaintPayload must not discard in-flight refreshAgentHistory response");

    // (c) Updating history via paintAgentHistory while awaiting stale nativeAgent:triage must prevent fresh payload from resurrecting old proposals.
    h.run(`
      globalThis.__resolveTriage = null;
      const origCall = call;
      call = (channel, args) => {
        if (channel === "nativeAgent:home:todosCached") {
          return Promise.resolve({ stale: true, sections: [], runs: latestAgentRuns, proposals: latestAgentProposals });
        }
        if (channel === "nativeAgent:history") {
          return Promise.resolve({ runs: latestAgentRuns, proposals: latestAgentProposals });
        }
        if (channel === "nativeAgent:triage") {
          return new Promise((resolve) => { globalThis.__resolveTriage = resolve; });
        }
        return origCall(channel, args);
      };
    `);
    const pStaleTriage = h.run(`loadAgent({ overlay: false })`);
    await new Promise((resolve) => setTimeout(resolve, 0));
    h.run(`paintAgentHistory({ runs: [{ id: "run-triage-mutated", name: "Mutated", status: "completed" }], proposals: [{ id: "prop-triage", runId: "run-triage-mutated", subject: "Triage", labelName: "Work", status: "confirmed" }] })`);
    h.run(`globalThis.__resolveTriage({ stale: false, sections: [], runs: [{ id: "run-triage-old", name: "OldTriage", status: "completed" }], proposals: [{ id: "prop-triage", runId: "run-triage-old", subject: "Triage", labelName: "Work", status: "pending" }] })`);
    await pStaleTriage;
    const afterTriageRace = JSON.parse(h.run(`JSON.stringify({
      runs: latestAgentRuns.map(r => r.id),
      status: latestAgentProposals[0]?.status,
      payloadRuns: agentPaintPayload.runs.map(r => r.id),
      payloadStatus: agentPaintPayload.proposals[0]?.status,
    })`));
    assert.deepEqual(afterTriageRace, {
      runs: ["run-triage-mutated"],
      status: "confirmed",
      payloadRuns: ["run-triage-mutated"],
      payloadStatus: "confirmed",
    }, "fresh nativeAgent:triage must not resurrect old proposal after paintAgentHistory update");
  } finally {
    h.dom.window.close();
  }
}

function testBug4ProposalRunFilterAutoReset() {
  const h = bootHarness();
  try {
    const proposalsEl = h.doc.getElementById("agent-proposals");
    const runs = [
      { id: "run-a", name: "Run A", status: "completed", triggerSource: "manual" },
      { id: "run-b", name: "Run B", status: "completed", triggerSource: "scheduled" },
    ];
    const bothPending = [
      { id: "p-a", runId: "run-a", subject: "From A", labelName: "Alpha", status: "pending" },
      { id: "p-b", runId: "run-b", subject: "From B", labelName: "Beta", status: "pending" },
    ];

    // While run-a still has a pending proposal, filter remains active.
    h.run(`
      latestAgentRuns = ${JSON.stringify(runs)};
      activeProposalRunFilter = "run-a";
      paintAgentHistory({ runs: ${JSON.stringify(runs)}, proposals: ${JSON.stringify(bothPending)} });
    `);
    assert.equal(h.run(`activeProposalRunFilter`), "run-a");
    assert.equal(proposalsEl.querySelectorAll(".proposal-row").length, 1);
    assert.ok(proposalsEl.textContent.includes("From A"));

    // Once run-a's last pending proposal is confirmed while run-b still has pending proposals, filter resets automatically.
    const onlyBPending = [
      { id: "p-a", runId: "run-a", subject: "From A", labelName: "Alpha", status: "confirmed" },
      { id: "p-b", runId: "run-b", subject: "From B", labelName: "Beta", status: "pending" },
    ];
    h.run(`paintAgentHistory({ runs: ${JSON.stringify(runs)}, proposals: ${JSON.stringify(onlyBPending)} })`);
    assert.equal(h.run(`activeProposalRunFilter`), "", "filter must auto-clear when filtered run has no pending proposals and others do");
    assert.equal(proposalsEl.querySelectorAll(".proposal-row").length, 1);
    assert.ok(proposalsEl.textContent.includes("From B"));
    assert.equal(proposalsEl.querySelector(".proposal-filter-bar"), null);

    // When NO run has any pending proposals left, keep empty run-specific message.
    h.run(`
      activeProposalRunFilter = "run-b";
      paintAgentHistory({ runs: ${JSON.stringify(runs)}, proposals: [] });
    `);
    assert.equal(h.run(`activeProposalRunFilter`), "run-b");
    assert.match(proposalsEl.textContent, /No pending move proposals for this run\./);
  } finally {
    h.dom.window.close();
  }
}

(async () => {
  testBug1DryRunPeekAccountId();
  testBug2SenderKeepLatestGuardAndTieBreak();
  await testBug3AgentHistoryGenerationGuard();
  testBug4ProposalRunFilterAutoReset();
  console.log("check-1391-renderer-bugs: ok");
})().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
