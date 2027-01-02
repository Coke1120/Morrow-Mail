// Regression checks for R14-W3a renderer/timeline.js P1 fixes:
// 1. Cross-account switch -> Timeline open() / Case mode prepare failure must not leak previous account's #timeline-selection / #timeline-candidates DOM.
// 2. Closing and reopening Timeline during starting/cancelling must restore #timeline-form.hidden = false on cancelled/failed without breaking displayed saved results.
//
// Run offline JSDOM checks: node scripts/check-r14-w3a-timeline-ui-leak-fixes.js
// Run live Headless Chrome CDP checks: node scripts/check-r14-w3a-timeline-ui-leak-fixes.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { resolveChromiumExecutable, launchCdpBrowser, waitForDevToolsUrl } = require("./lib/test-chromium");
const fs = require("node:fs");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const { JSDOM } = require("jsdom");

const root = path.resolve(__dirname, "..");

function contentTypeFor(filePath) {
  if (filePath.endsWith(".js") || filePath.endsWith(".mjs")) return "text/javascript; charset=utf-8";
  if (filePath.endsWith(".css")) return "text/css; charset=utf-8";
  if (filePath.endsWith(".html")) return "text/html; charset=utf-8";
  if (filePath.endsWith(".json")) return "application/json; charset=utf-8";
  if (filePath.endsWith(".svg")) return "image/svg+xml";
  if (filePath.endsWith(".png")) return "image/png";
  return "application/octet-stream";
}

function tick(ms = 0) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function createScenarioHarness() {
  return `(() => {
    const state = {
      progressCb: null,
      prepareCalls: [],
      holdOpenPrepare: false,
      openPrepareHolders: [],
      failOpenPrepare: false,
      holdCasePrepare: false,
      failCasePrepare: false,
      casePrepareHolders: [],
      holdGet: false,
      getHolders: [],
      holdGenerate: false,
      generateHolders: [],
      holdCancel: false,
      cancelHolders: [],
      savedRows: [
        { id: "tl-saved-1", generated_at: "2026-12-16T00:00:00Z" },
      ],
      savedDocs: {
        "tl-saved-1": {
          revision: 1,
          document: {
            timeline_id: "tl-saved-1",
            title: "Saved Timeline Result",
            display_timezone: "UTC",
            coverage: { included_message_count: 2, selected_message_count: 2, omitted_message_count: 0 },
            case_scope: { search_count: 1, limited_search_count: 0 },
            case_report: {
              current_status: [{ text: "Contract review in progress", uncertainty: "Awaiting countersignature", source_message_ids: ["m-saved-1"] }],
              follow_ups: [{ text: "Confirm final clause wording", uncertainty: "Owner unassigned", source_message_ids: ["m-saved-1"] }],
              gaps: [],
              dates: [{ kind: "deadline", date_text: "2026-12-20", text: "Target sign-off date", uncertainty: "Tentative", source_message_ids: ["m-saved-2"] }],
            },
            events: [
              {
                occurred_at: "2026-12-16T00:00:00Z",
                date_source: "Header Date",
                phase: "main",
                summary: "Saved event summary",
                from: { name: "Sender", address: "sender@example.test" },
                to: [{ name: "Recipient", address: "recipient@example.test" }],
                cc: [],
                attachments: [],
                open_actions: [],
                unclear: [],
                source_thread_id: "th-1",
                source_message_id: "m-saved-1",
              },
              {
                occurred_at: "2026-12-17T00:00:00Z",
                date_source: "Header Date",
                phase: "background",
                summary: "Background reference note",
                from: { name: "Advisor", address: "advisor@example.test" },
                to: [{ name: "Recipient", address: "recipient@example.test" }],
                cc: [],
                attachments: [],
                open_actions: [],
                unclear: [],
                source_thread_id: "th-2",
                source_message_id: "m-saved-2",
              },
            ],
          },
        },
      },
    };
    const api = {
      on(ch, fn) { if (ch === "timeline:progress") state.progressCb = fn; },
      removeListener() {},
      async invoke(ch, p = {}) {
        if (ch === "timeline:prepare") {
          if (p.contextOnly) {
            if (state.holdCasePrepare) {
              return new Promise((resolve) => { state.casePrepareHolders.push(resolve); });
            }
            if (state.failCasePrepare) {
              return { success: false, error: { code: "ai-consent-required", calls: 0 } };
            }
            const acc = p.selection?.messages?.[0]?.accountId || "acc-a";
            return {
              success: true,
              data: {
                manifestToken: "tok-case-" + acc,
                optionsDigest: "dig-case-" + acc,
                allowed: true,
                accounts: [acc + "@example.test"],
                threads: 1,
                coverage: { selected_message_count: 1, included_message_count: 1, omitted_message_count: 0 },
                limits: { calls: 1, outputTokens: 100, jobMs: 60000, inputBytes: 1000, sourceBytes: 1000 },
              },
            };
          }
          if (state.failOpenPrepare) {
            return { success: false, error: { code: "ai-consent-required", calls: 0 } };
          }
          const msg = p.selection?.messages?.[0] || {};
          state.prepareCalls.push(msg.messageId || "");
          const acc = msg.accountId || "acc-a";
          const payload = {
            success: true,
            data: {
              manifestToken: "tok-" + acc,
              optionsDigest: "dig-" + acc,
              allowed: true,
              accounts: [acc + "@example.test"],
              threads: 1,
              coverage: { selected_message_count: 1, included_message_count: 1, omitted_message_count: 0 },
              limits: { calls: 1, outputTokens: 100, jobMs: 60000, inputBytes: 1000, sourceBytes: 1000 },
              messages: [
                {
                  messageId: msg.messageId || "msg-a1",
                  accountId: acc,
                  subject: acc === "acc-a" ? "Account A Confidential Deal" : "Account B Message",
                  from: acc + "@example.test",
                  date: "2026-12-16T00:00:00Z",
                  dateSource: "Header Date",
                  complete: true,
                },
              ],
            },
          };
          if (state.holdOpenPrepare) {
            return new Promise((resolve) => { state.openPrepareHolders.push(() => resolve(payload)); });
          }
          return payload;
        }
        if (ch === "timeline:check") return { success: true, data: {} };
        if (ch === "timeline:search") {
          return {
            success: true,
            data: {
              matched: 1,
              queryCapped: false,
              limited: false,
              messages: [
                {
                  messageId: "msg-a-cand-1",
                  accountId: "acc-a",
                  subject: "Account A Candidate Leak",
                  from: "alice-secret@acc-a.test",
                  date: "2026-12-16T00:00:00Z",
                  dateSource: "Header Date",
                  complete: true,
                },
              ],
            },
          };
        }
        if (ch === "timeline:list") return { success: true, data: state.savedRows };
        if (ch === "timeline:get") {
          const doc = state.savedDocs[p.id];
          const reply = doc ? { success: true, data: doc } : { success: false, error: { code: "timeline-not-found" } };
          if (state.holdGet) {
            return new Promise((resolve) => { state.getHolders.push(() => resolve(reply)); });
          }
          return reply;
        }
        if (ch === "timeline:source") {
          return {
            success: true,
            data: {
              subject: "Account A Secret Source",
              from: "a@acc-a.test",
              to: [],
              cc: [],
              date: "2026-12-16T00:00:00Z",
              dateSource: "Header Date",
              complete: true,
              text: "Confidential Account A cached body",
            },
          };
        }
        if (ch === "timeline:generate") {
          if (state.holdGenerate) {
            return new Promise((resolve, reject) => { state.generateHolders.push({ resolve, reject }); });
          }
          return { success: true, data: { jobId: "job-auto" } };
        }
        if (ch === "timeline:cancel") {
          if (state.holdCancel) {
            return new Promise((resolve, reject) => { state.cancelHolders.push({ resolve, reject }); });
          }
          return { success: true, data: {} };
        }
        return { success: true, data: {} };
      },
    };
    return { state, api };
  })()`;
}

async function runAssertions(evalPage) {
  const res = await evalPage(`(async () => {
    const wait = (ms = 10) => new Promise((r) => setTimeout(r, ms));
    const { state, api } = ${createScenarioHarness()};
    const tl = window.morrowTimeline.mount({ api });

    // --- Bug 1: Cross-account Case DOM leak when switching accounts and Case prepare fails (or is in-flight) ---
    await tl.open({ id: "msg-a1", accountId: "acc-a", subject: "Account A Confidential Deal", from: "a@acc-a.test" });
    document.getElementById("timeline-mode").value = "case";
    document.getElementById("timeline-mode").dispatchEvent(new Event("change"));
    await wait(20);
    document.getElementById("timeline-search").value = "confidential";
    document.getElementById("timeline-search-button").click();
    await wait(20);
    const accASelBeforeClose = document.getElementById("timeline-selection").children.length;
    const accACandBeforeClose = document.getElementById("timeline-candidates").children.length;

    document.getElementById("timeline-close").click();
    await wait(260);

    state.failOpenPrepare = true;
    state.holdCasePrepare = true;
    await tl.open({ id: "msg-b1", accountId: "acc-b", subject: "Account B Clean", from: "b@acc-b.test" });
    const afterOpenB = {
      selCount: document.getElementById("timeline-selection").children.length,
      candCount: document.getElementById("timeline-candidates").children.length,
    };

    document.getElementById("timeline-mode").value = "case";
    document.getElementById("timeline-mode").dispatchEvent(new Event("change"));
    await wait(10);
    const duringCasePrepareB = {
      caseHidden: document.getElementById("timeline-case").hidden,
      selCount: document.getElementById("timeline-selection").children.length,
      candCount: document.getElementById("timeline-candidates").children.length,
      caseText: document.getElementById("timeline-case").textContent,
    };
    state.casePrepareHolders.shift()({ success: false, error: { code: "ai-consent-required", calls: 0 } });
    await wait(20);
    const afterCaseFailB = {
      caseHidden: document.getElementById("timeline-case").hidden,
      selCount: document.getElementById("timeline-selection").children.length,
      candCount: document.getElementById("timeline-candidates").children.length,
      caseText: document.getElementById("timeline-case").textContent,
    };

    document.getElementById("timeline-close").click();
    await wait(260);

    // --- Bug 2a: Close & reopen during cancelling -> progress phase=cancelled must restore #timeline-form.hidden = false ---
    state.failOpenPrepare = false;
    state.holdCasePrepare = false;
    state.holdGenerate = true;
    state.holdCancel = true;

    await tl.open({ id: "msg-a2", accountId: "acc-a", subject: "Account A Job", from: "a@acc-a.test" });
    document.getElementById("timeline-mode").value = "case";
    document.getElementById("timeline-mode").dispatchEvent(new Event("change"));
    await wait(20);
    document.querySelector("#timeline-selection .timeline-source-button").click();
    await wait(20);
    const accASourceBeforeClose = document.getElementById("timeline-source-content").textContent;
    document.getElementById("timeline-search").value = "secret";
    document.getElementById("timeline-search-button").click();
    await wait(20);
    document.getElementById("timeline-mode").value = "thread";
    document.getElementById("timeline-mode").dispatchEvent(new Event("change"));
    await wait(20);
    document.getElementById("timeline-keywords").value = "secret-keyword";
    document.getElementById("timeline-form").dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await wait(20);
    state.generateHolders.shift().resolve({ success: true, data: { jobId: "job-cancel-1" } });
    await wait(20);
    document.getElementById("timeline-close").click();
    await wait(260);

    await tl.open({ id: "msg-b2", accountId: "acc-b", subject: "Account B Reopen", from: "b@acc-b.test" });
    const blockedWhileCancelling = {
      formHidden: document.getElementById("timeline-form").hidden,
      sourceHidden: document.getElementById("timeline-source").hidden,
      sourceContentText: document.getElementById("timeline-source-content").textContent,
    };
    state.cancelHolders.shift().resolve({ success: true, data: {} });
    await wait(10);
    await state.progressCb({ jobId: "job-cancel-1", phase: "cancelled", code: "timeline-cancelled", calls: 0 });
    await wait(20);
    const afterCancelProgress = {
      formHidden: document.getElementById("timeline-form").hidden,
      generateDisabled: document.getElementById("timeline-generate").disabled,
      busyHidden: document.getElementById("timeline-busy").hidden,
      cancelHidden: document.getElementById("timeline-cancel").hidden,
      selCount: document.getElementById("timeline-selection").children.length,
      candCount: document.getElementById("timeline-candidates").children.length,
      keywordsVal: document.getElementById("timeline-keywords").value,
      threadScope: document.getElementById("timeline-thread-scope").textContent,
      caseTitle: document.getElementById("timeline-case-title").value,
      sourceHidden: document.getElementById("timeline-source").hidden,
      sourceContentLen: document.getElementById("timeline-source-content").children.length,
      sourceContentText: document.getElementById("timeline-source-content").textContent,
      status: document.getElementById("timeline-status").textContent,
    };
    document.getElementById("timeline-mode").value = "case";
    document.getElementById("timeline-mode").dispatchEvent(new Event("change"));
    await wait(20);
    const afterCancelCaseSwitch = {
      caseHidden: document.getElementById("timeline-case").hidden,
      selCount: document.getElementById("timeline-selection").children.length,
      caseScope: document.getElementById("timeline-case-scope").textContent,
      caseText: document.getElementById("timeline-case").textContent,
    };
    document.getElementById("timeline-close").click();
    await wait(260);

    // --- Bug 2b: Close & reopen during starting -> progress phase=failed must initialize reopened email ---
    await tl.open({ id: "msg-b3", accountId: "acc-b", subject: "Reopen Failed", from: "b@acc-b.test" });
    document.getElementById("timeline-form").dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await wait(20);
    // Close during starting (before timeline:generate resolves)
    document.getElementById("timeline-close").click();
    await wait(260);
    await tl.open({ id: "msg-b4", accountId: "acc-b", subject: "Blocked Starting", from: "b@acc-b.test" });
    const hiddenWhileStarting = document.getElementById("timeline-form").hidden;
    state.generateHolders.shift().resolve({ success: true, data: { jobId: "job-fail-1" } });
    await wait(20);
    state.cancelHolders.shift().resolve({ success: true, data: {} });
    await wait(10);
    await state.progressCb({ jobId: "job-fail-1", phase: "failed", code: "timeline-validation", calls: 1 });
    await wait(20);
    const afterFailProgress = {
      formHidden: document.getElementById("timeline-form").hidden,
      generateDisabled: document.getElementById("timeline-generate").disabled,
      busyHidden: document.getElementById("timeline-busy").hidden,
      cancelHidden: document.getElementById("timeline-cancel").hidden,
      threadScope: document.getElementById("timeline-thread-scope").textContent,
      caseTitle: document.getElementById("timeline-case-title").value,
      sourceContentText: document.getElementById("timeline-source-content").textContent,
      status: document.getElementById("timeline-status").textContent,
    };
    document.getElementById("timeline-mode").value = "case";
    document.getElementById("timeline-mode").dispatchEvent(new Event("change"));
    await wait(20);
    const afterFailCaseSwitch = {
      caseHidden: document.getElementById("timeline-case").hidden,
      caseText: document.getElementById("timeline-case").textContent,
    };
    document.getElementById("timeline-close").click();
    await wait(260);

    // --- Bug 2c: Close & reopen during starting -> timeline:generate rejects before jobId -> must initialize reopened email ---
    await tl.open({ id: "msg-b5", accountId: "acc-b", subject: "Generate Reject", from: "b@acc-b.test" });
    document.getElementById("timeline-form").dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await wait(20);
    document.getElementById("timeline-close").click();
    await wait(260);
    await tl.open({ id: "msg-b6", accountId: "acc-b", subject: "Blocked Before Reject", from: "b@acc-b.test" });
    const hiddenBeforeReject = document.getElementById("timeline-form").hidden;
    state.generateHolders.shift().reject(Object.assign(new Error("Timeline operation failed"), { code: "timeline-busy" }));
    await wait(20);
    const afterGenerateReject = {
      formHidden: document.getElementById("timeline-form").hidden,
      generateDisabled: document.getElementById("timeline-generate").disabled,
      busyHidden: document.getElementById("timeline-busy").hidden,
      cancelHidden: document.getElementById("timeline-cancel").hidden,
      threadScope: document.getElementById("timeline-thread-scope").textContent,
      caseTitle: document.getElementById("timeline-case-title").value,
      sourceContentText: document.getElementById("timeline-source-content").textContent,
      status: document.getElementById("timeline-status").textContent,
    };
    document.getElementById("timeline-mode").value = "case";
    document.getElementById("timeline-mode").dispatchEvent(new Event("change"));
    await wait(20);
    const afterRejectCaseSwitch = {
      caseHidden: document.getElementById("timeline-case").hidden,
      caseText: document.getElementById("timeline-case").textContent,
    };
    document.getElementById("timeline-close").click();
    await wait(260);

    // --- Bug 2e: Close & reopen -> completed progress whose load() fails must initialize reopened email ---
    await tl.open({ id: "msg-b9a", accountId: "acc-a", subject: "Completed Load Fail Seed", from: "a@acc-a.test" });
    document.getElementById("timeline-form").dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await wait(20);
    state.generateHolders.shift().resolve({ success: true, data: { jobId: "job-load-fail-1" } });
    await wait(20);
    document.getElementById("timeline-close").click();
    await wait(260);
    await tl.open({ id: "msg-b9", accountId: "acc-b", subject: "Completed Load Fail Reopen", from: "b@acc-b.test" });
    state.cancelHolders.shift().resolve({ success: true, data: {} });
    await wait(10);
    await state.progressCb({ jobId: "job-load-fail-1", phase: "completed", timelineId: "tl-missing" });
    await wait(20);
    const afterCompletedLoadFail = {
      formHidden: document.getElementById("timeline-form").hidden,
      generateDisabled: document.getElementById("timeline-generate").disabled,
      threadScope: document.getElementById("timeline-thread-scope").textContent,
      caseTitle: document.getElementById("timeline-case-title").value,
      status: document.getElementById("timeline-status").textContent,
    };
    document.getElementById("timeline-close").click();
    await wait(260);

    // --- Bug 2f: Closing dialog again before cancelled or generate-reject settles must not trigger open() or unhide zombie form ---
    await tl.open({ id: "msg-b10a", accountId: "acc-a", subject: "Close Before Cancel", from: "a@acc-a.test" });
    document.getElementById("timeline-form").dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await wait(20);
    state.generateHolders.shift().resolve({ success: true, data: { jobId: "job-close-again-1" } });
    await wait(20);
    document.getElementById("timeline-close").click();
    await wait(260);
    await tl.open({ id: "msg-b10", accountId: "acc-b", subject: "Reopen Then Close Before Cancel", from: "b@acc-b.test" });
    document.getElementById("timeline-close").click();
    await wait(260);
    state.cancelHolders.shift().resolve({ success: true, data: {} });
    await wait(10);
    await state.progressCb({ jobId: "job-close-again-1", phase: "cancelled", code: "timeline-cancelled", calls: 0 });
    await wait(20);
    const afterCloseBeforeCancel = {
      dialogOpen: document.getElementById("timeline-dialog").open,
      formHidden: document.getElementById("timeline-form").hidden,
      preparedB10: state.prepareCalls.includes("msg-b10"),
    };

    await tl.open({ id: "msg-b11a", accountId: "acc-a", subject: "Close Before Reject", from: "a@acc-a.test" });
    document.getElementById("timeline-form").dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await wait(20);
    document.getElementById("timeline-close").click();
    await wait(260);
    await tl.open({ id: "msg-b11", accountId: "acc-b", subject: "Reopen Then Close Before Reject", from: "b@acc-b.test" });
    document.getElementById("timeline-close").click();
    await wait(260);
    state.generateHolders.shift().reject(Object.assign(new Error("Timeline operation failed"), { code: "timeline-busy" }));
    await wait(20);
    const afterCloseBeforeReject = {
      dialogOpen: document.getElementById("timeline-dialog").open,
      formHidden: document.getElementById("timeline-form").hidden,
      preparedB11: state.prepareCalls.includes("msg-b11"),
    };

    // --- Bug 2d: Displayed saved timeline result (stored) must keep #timeline-form.hidden = true ---
    state.holdGenerate = false;
    state.holdCancel = false;
    await tl.open({ id: "msg-b7", accountId: "acc-b", subject: "Saved Result View", from: "b@acc-b.test" });
    document.querySelector("#timeline-saved button").click();
    await wait(20);
    const savedResultOpen = {
      formHidden: document.getElementById("timeline-form").hidden,
      exportsHidden: document.getElementById("timeline-exports").hidden,
      resultText: document.getElementById("timeline-result").textContent,
    };
    // Stale cancelled progress for a non-active job must not disturb displayed result
    await state.progressCb({ jobId: "stale-job", phase: "cancelled", code: "timeline-cancelled", calls: 0 });
    const savedAfterStale = {
      formHidden: document.getElementById("timeline-form").hidden,
      exportsHidden: document.getElementById("timeline-exports").hidden,
    };
    // Completed progress while dialog open loads saved result and hides form
    document.getElementById("timeline-close").click();
    await wait(260);
    state.holdGenerate = true;
    await tl.open({ id: "msg-b8", accountId: "acc-b", subject: "Completed View", from: "b@acc-b.test" });
    document.getElementById("timeline-form").dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    await wait(20);
    state.generateHolders.shift().resolve({ success: true, data: { jobId: "job-done-1" } });
    await wait(20);
    await state.progressCb({ jobId: "job-done-1", phase: "completed", timelineId: "tl-saved-1" });
    await wait(20);
    const completedResultOpen = {
      formHidden: document.getElementById("timeline-form").hidden,
      exportsHidden: document.getElementById("timeline-exports").hidden,
      resultText: document.getElementById("timeline-result").textContent,
    };

    // --- W3-C: Immediate centre-centre busy overlay during preflight scan & saved-timeline load + .ico SVGs ---
    document.getElementById("timeline-close").click();
    await wait(260);
    state.holdGenerate = false;
    state.holdOpenPrepare = true;
    const openPreflightPromise = tl.open({ id: "msg-w3c-1", accountId: "acc-b", subject: "W3C Preflight", from: "b@acc-b.test" });
    await wait(10);
    const busyDuringPreflight = {
      busyHidden: document.getElementById("timeline-busy").hidden,
      busyHasSpin: !!document.querySelector("#timeline-busy .page-busy-spin"),
      busyLabel: document.querySelector("#timeline-busy .body-pending-label")?.textContent || "",
    };
    state.holdOpenPrepare = false;
    state.openPrepareHolders.shift()();
    await openPreflightPromise;
    await wait(20);
    const busyAfterPreflight = document.getElementById("timeline-busy").hidden;

    state.holdGet = true;
    document.querySelector("#timeline-saved button").click();
    await wait(10);
    const busyDuringSavedLoad = {
      busyHidden: document.getElementById("timeline-busy").hidden,
      busyHasSpin: !!document.querySelector("#timeline-busy .page-busy-spin"),
      busyLabel: document.querySelector("#timeline-busy .body-pending-label")?.textContent || "",
    };
    state.holdGet = false;
    state.getHolders.shift()();
    await wait(20);
    const busyAfterSavedLoad = document.getElementById("timeline-busy").hidden;

    const svgs = [...document.querySelectorAll("#timeline-dialog svg")].map((svg) => ({
      cls: svg.getAttribute("class") || "",
      viewBox: svg.getAttribute("viewBox"),
      stroke: svg.getAttribute("stroke"),
      ariaHidden: svg.getAttribute("aria-hidden"),
      icoParts: svg.querySelectorAll(".ico-p").length,
    }));
    const phaseBadges = [...document.querySelectorAll("#timeline-result .timeline-phase")].map((el) => ({
      text: el.textContent,
      phase: el.dataset.phase,
    }));
    const caseSections = document.querySelectorAll("#timeline-result .timeline-case-section").length;

    return {
      accASelBeforeClose,
      accACandBeforeClose,
      afterOpenB,
      duringCasePrepareB,
      afterCaseFailB,
      accASourceBeforeClose,
      blockedWhileCancelling,
      afterCancelProgress,
      afterCancelCaseSwitch,
      hiddenWhileStarting,
      afterFailProgress,
      afterFailCaseSwitch,
      hiddenBeforeReject,
      afterGenerateReject,
      afterRejectCaseSwitch,
      afterCompletedLoadFail,
      afterCloseBeforeCancel,
      afterCloseBeforeReject,
      savedResultOpen,
      savedAfterStale,
      completedResultOpen,
      busyDuringPreflight,
      busyAfterPreflight,
      busyDuringSavedLoad,
      busyAfterSavedLoad,
      svgs,
      phaseBadges,
      caseSections,
    };
  })()`);

  assert.equal(res.accASelBeforeClose, 1);
  assert.equal(res.accACandBeforeClose, 1);
  assert.match(res.accASourceBeforeClose, /Confidential Account A cached body/);
  assert.equal(res.afterOpenB.selCount, 0, "open() must clear #timeline-selection DOM");
  assert.equal(res.afterOpenB.candCount, 0, "open() must clear #timeline-candidates DOM");
  assert.equal(res.duringCasePrepareB.caseHidden, false);
  assert.equal(res.duringCasePrepareB.selCount, 0, "switching to Case mode must not leak prior account selection during prepare");
  assert.equal(res.duringCasePrepareB.candCount, 0, "switching to Case mode must not leak prior account candidates during prepare");
  assert.doesNotMatch(res.duringCasePrepareB.caseText, /Account A/);
  assert.equal(res.afterCaseFailB.selCount, 0, "failed Case prepare must leave #timeline-selection empty");
  assert.equal(res.afterCaseFailB.candCount, 0, "failed Case prepare must leave #timeline-candidates empty");
  assert.doesNotMatch(res.afterCaseFailB.caseText, /Account A/);

  assert.equal(res.blockedWhileCancelling.formHidden, true);
  assert.equal(res.blockedWhileCancelling.sourceHidden, true);
  assert.equal(res.blockedWhileCancelling.sourceContentText, "", "blocked cross-account open must clear #timeline-source-content DOM");
  assert.equal(res.afterCancelProgress.formHidden, false, "cancelled progress after close+reopen must restore #timeline-form");
  assert.equal(res.afterCancelProgress.generateDisabled, false, "cancelled progress after close+reopen must initialize reopened email so #timeline-generate is enabled");
  assert.equal(res.afterCancelProgress.busyHidden, true);
  assert.equal(res.afterCancelProgress.cancelHidden, true);
  assert.equal(res.afterCancelProgress.selCount, 0, "restored form after cross-account reopen must not leak prior selection DOM");
  assert.equal(res.afterCancelProgress.candCount, 0, "restored form after cross-account reopen must not leak prior candidate DOM");
  assert.equal(res.afterCancelProgress.keywordsVal, "", "restored form after close+reopen must not leak prior keywords");
  assert.match(res.afterCancelProgress.threadScope, /acc-b@example\.test/);
  assert.equal(res.afterCancelProgress.caseTitle, "Account B Reopen");
  assert.equal(res.afterCancelProgress.sourceHidden, true);
  assert.equal(res.afterCancelProgress.sourceContentLen, 0);
  assert.equal(res.afterCancelProgress.sourceContentText, "");
  assert.match(res.afterCancelProgress.status, /Generation cancelled.*No AI request was started/);
  assert.equal(res.afterCancelCaseSwitch.caseHidden, false, "switching #timeline-mode to case after cancelled settlement must show #timeline-case");
  assert.equal(res.afterCancelCaseSwitch.selCount, 1);
  assert.match(res.afterCancelCaseSwitch.caseScope, /acc-b@example\.test/);
  assert.match(res.afterCancelCaseSwitch.caseText, /Account B Message/);
  assert.doesNotMatch(res.afterCancelCaseSwitch.caseText, /Account A/);

  assert.equal(res.hiddenWhileStarting, true);
  assert.equal(res.afterFailProgress.formHidden, false, "failed progress after close+reopen must restore #timeline-form");
  assert.equal(res.afterFailProgress.generateDisabled, false, "failed progress after close+reopen must enable #timeline-generate");
  assert.equal(res.afterFailProgress.busyHidden, true);
  assert.equal(res.afterFailProgress.cancelHidden, true);
  assert.match(res.afterFailProgress.threadScope, /acc-b@example\.test/);
  assert.equal(res.afterFailProgress.caseTitle, "Blocked Starting");
  assert.equal(res.afterFailProgress.sourceContentText, "");
  assert.match(res.afterFailProgress.status, /AI output failed validation.*1 AI request was attempted/);
  assert.equal(res.afterFailCaseSwitch.caseHidden, false, "switching #timeline-mode to case after failed settlement must show #timeline-case");
  assert.doesNotMatch(res.afterFailCaseSwitch.caseText, /Account A/);

  assert.equal(res.hiddenBeforeReject, true);
  assert.equal(res.afterGenerateReject.formHidden, false, "rejected generate after close+reopen must restore #timeline-form");
  assert.equal(res.afterGenerateReject.generateDisabled, false, "rejected generate after close+reopen must enable #timeline-generate");
  assert.equal(res.afterGenerateReject.busyHidden, true);
  assert.equal(res.afterGenerateReject.cancelHidden, true);
  assert.match(res.afterGenerateReject.threadScope, /acc-b@example\.test/);
  assert.equal(res.afterGenerateReject.caseTitle, "Blocked Before Reject");
  assert.equal(res.afterGenerateReject.sourceContentText, "");
  assert.match(res.afterGenerateReject.status, /Generation cancelled.*No AI request was started/);
  assert.equal(res.afterRejectCaseSwitch.caseHidden, false, "switching #timeline-mode to case after generate-reject settlement must show #timeline-case");
  assert.doesNotMatch(res.afterRejectCaseSwitch.caseText, /Account A/);

  assert.equal(res.afterCompletedLoadFail.formHidden, false);
  assert.equal(res.afterCompletedLoadFail.generateDisabled, false);
  assert.match(res.afterCompletedLoadFail.threadScope, /acc-b@example\.test/);
  assert.equal(res.afterCompletedLoadFail.caseTitle, "Completed Load Fail Reopen");
  assert.match(res.afterCompletedLoadFail.status, /saved timeline is no longer available/i);

  assert.equal(res.afterCloseBeforeCancel.dialogOpen, false);
  assert.equal(res.afterCloseBeforeCancel.formHidden, true, "closing dialog again before cancel settlement must not expose zombie form");
  assert.equal(res.afterCloseBeforeCancel.preparedB10, false, "closing dialog again before cancel settlement must not trigger open()");
  assert.equal(res.afterCloseBeforeReject.dialogOpen, false);
  assert.equal(res.afterCloseBeforeReject.formHidden, true, "closing dialog again before generate reject must not expose zombie form");
  assert.equal(res.afterCloseBeforeReject.preparedB11, false, "closing dialog again before generate reject must not trigger open()");

  assert.equal(res.savedResultOpen.formHidden, true);
  assert.equal(res.savedResultOpen.exportsHidden, false);
  assert.match(res.savedResultOpen.resultText, /Saved Timeline Result/);
  assert.equal(res.savedAfterStale.formHidden, true);
  assert.equal(res.savedAfterStale.exportsHidden, false);
  assert.equal(res.completedResultOpen.formHidden, true);
  assert.equal(res.completedResultOpen.exportsHidden, false);
  assert.match(res.completedResultOpen.resultText, /Saved Timeline Result/);

  // W3-C assertions: immediate centre-centre busy state on preflight & saved load, .ico SVGs, case cards & phase badges
  assert.equal(res.busyDuringPreflight.busyHidden, false, "#timeline-busy must appear immediately during preflight scan");
  assert.equal(res.busyDuringPreflight.busyHasSpin, true, "#timeline-busy must contain .page-busy-spin during preflight scan");
  assert.ok(res.busyDuringPreflight.busyLabel.length > 0, "#timeline-busy must show a label during preflight scan");
  assert.equal(res.busyAfterPreflight, true, "#timeline-busy must hide once preflight settles");

  assert.equal(res.busyDuringSavedLoad.busyHidden, false, "#timeline-busy must appear immediately during saved-timeline load");
  assert.equal(res.busyDuringSavedLoad.busyHasSpin, true, "#timeline-busy must contain .page-busy-spin during saved-timeline load");
  assert.match(res.busyDuringSavedLoad.busyLabel, /Loading saved timeline/i);
  assert.equal(res.busyAfterSavedLoad, true, "#timeline-busy must hide once saved-timeline load settles");

  assert.ok(res.svgs.length >= 10, `Expected >= 10 .ico SVGs in #timeline-dialog, found ${res.svgs.length}`);
  for (const svg of res.svgs) {
    assert.match(svg.cls, /\bico\b/, `Dynamic SVG missing .ico class: ${JSON.stringify(svg)}`);
    assert.equal(svg.viewBox, "0 0 24 24", `Dynamic SVG must use viewBox="0 0 24 24": ${JSON.stringify(svg)}`);
    assert.equal(svg.stroke, "currentColor", `Dynamic SVG must use currentColor stroke: ${JSON.stringify(svg)}`);
    assert.equal(svg.ariaHidden, "true", `Dynamic SVG must set aria-hidden="true": ${JSON.stringify(svg)}`);
    assert.ok(svg.icoParts >= 1, `Dynamic SVG must include at least one .ico-p part: ${JSON.stringify(svg)}`);
  }
  assert.equal(res.caseSections, 4, "Case report must render 4 structured .timeline-case-section cards");
  assert.deepEqual(JSON.parse(JSON.stringify(res.phaseBadges)), [
    { text: "Main", phase: "main" },
    { text: "Background", phase: "background" },
  ]);
}

function checkStaticW3cContracts() {
  const jsSrc = fs.readFileSync(path.join(root, "renderer", "timeline.js"), "utf8");
  const cssSrc = fs.readFileSync(path.join(root, "renderer", "timeline.css"), "utf8");
  assert.doesNotMatch(jsSrc, /\b(?:innerHTML|outerHTML|insertAdjacentHTML)\b/, "timeline.js must have 0 innerHTML/outerHTML/insertAdjacentHTML");
  assert.doesNotMatch(jsSrc, /\.style\./, "timeline.js must have 0 inline .style.* mutations");
  assert.doesNotMatch(jsSrc, /svg\w*\.classList\./i, "timeline.js must use setAttribute('class', ...) on SVGs, never classList");
  assert.match(cssSrc, /@media\s*\(prefers-reduced-motion:\s*reduce\)/, "timeline.css must guard prefers-reduced-motion: reduce");
  assert.match(cssSrc, /:root\[data-reduced-motion="1"\]/, "timeline.css must guard :root[data-reduced-motion='1']");
  assert.match(cssSrc, /#timeline-dialog\s+\.row\.between\s*\{[^}]*justify-content:\s*space-between/s, "timeline.css must style #timeline-dialog .row.between");
}

async function runOfflineTests() {
  checkStaticW3cContracts();
  const html = fs.readFileSync(path.join(root, "renderer", "index.html"), "utf8");
  const dom = new JSDOM(html, { url: "https://fixture.invalid/", runScripts: "outside-only", pretendToBeVisual: true });
  try {
    const { window } = dom;
    window.HTMLElement.prototype.scrollIntoView = () => {};
    window.matchMedia = () => ({ matches: true, addEventListener() {}, removeEventListener() {} });
    window.requestAnimationFrame = (fn) => setTimeout(() => fn(Date.now()), 0);
    window.cancelAnimationFrame = (id) => clearTimeout(id);
    if (!window.HTMLDialogElement.prototype.showModal) {
      window.HTMLDialogElement.prototype.showModal = function () {
        this.open = true;
        this.setAttribute("open", "");
      };
      window.HTMLDialogElement.prototype.close = function () {
        this.open = false;
        this.removeAttribute("open");
        this.dispatchEvent(new window.Event("close"));
      };
    }
    const ctx = dom.getInternalVMContext();
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "motion.bundle.js"), "utf8"), ctx);
    vm.runInContext(fs.readFileSync(path.join(root, "renderer", "timeline.js"), "utf8"), ctx);
    await runAssertions((code) => vm.runInContext(code, ctx));
    console.log("r14-w3a-timeline-ui-leak-fixes-ok (JSDOM verified)");
  } finally {
    dom.window.close();
  }
}

function findChrome() {
  return resolveChromiumExecutable({ required: false }) || null;
}

function startStaticServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      const cleanUrl = decodeURIComponent((req.url || "/").split("?")[0]);
      if (cleanUrl === "/favicon.ico") {
        res.writeHead(204).end();
        return;
      }
      if (cleanUrl === "/renderer/features-catalog.js" && !fs.existsSync(path.join(root, "renderer", "features-catalog.js"))) {
        res.writeHead(200, { "Content-Type": "text/javascript; charset=utf-8" }).end("");
        return;
      }
      if (cleanUrl === "/renderer/app.js") {
        // Avoid double-mounting morrowTimeline from app.js boot() during isolated timeline.js CDP tests.
        res.writeHead(200, { "Content-Type": "text/javascript; charset=utf-8" }).end("");
        return;
      }
      const rel = cleanUrl === "/" ? "renderer/index.html" : cleanUrl.replace(/^\/+/, "");
      const target = path.resolve(root, rel);
      if (!target.startsWith(root + path.sep) && target !== root) {
        res.writeHead(403).end("Forbidden");
        return;
      }
      fs.readFile(target, (err, body) => {
        if (err) {
          res.writeHead(404).end("Not found");
          return;
        }
        res.writeHead(200, { "Content-Type": contentTypeFor(target) }).end(body);
      });
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, baseUrl: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function connectCdp(chromePath) {
  const session = launchCdpBrowser({
    executablePath: chromePath,
    args: [
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--no-first-run",
      "--no-default-browser-check",
      "--use-mock-keychain",
      "--remote-debugging-port=0",
      "about:blank",
    ],
    profilePrefix: "morrow-cdp-r14w3a-",
    spawnOptions: { stdio: ["ignore", "pipe", "pipe"] },
  });
  const { chrome, userDataDir } = session;
  let ws = null;
  try {
    const wsUrl = await waitForDevToolsUrl({ child: chrome, userDataDir, timeoutMs: 15000 });

    const targetRes = await fetch(`${wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "")}/json/new?about:blank`, { method: "PUT" });
    const target = await targetRes.json();
    ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  const errors = [];
  const loadWaiters = [];
  ws.addEventListener("message", (event) => {
    const msg = JSON.parse(event.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
      else resolve(msg.result);
    } else if (msg.method === "Page.loadEventFired") {
      for (const resolve of loadWaiters.splice(0)) resolve();
    } else if (msg.method === "Runtime.exceptionThrown") {
      errors.push(msg.params?.exceptionDetails?.text || "Runtime.exceptionThrown");
    } else if (msg.method === "Log.entryAdded" && msg.params?.entry?.level === "error") {
      errors.push(msg.params.entry.text);
    }
  });

  const cdp = (method, params = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const navigateAndWait = async (url) => {
    const loaded = new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`Timed out waiting for Page.loadEventFired: ${url}`)), 10000);
      loadWaiters.push(() => { clearTimeout(timer); resolve(); });
    });
    await cdp("Page.navigate", { url });
    await loaded;
  };
  const evalPage = async (expression) => {
    const res = await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (res.exceptionDetails) {
      throw new Error(`CDP eval error: ${res.exceptionDetails.exception?.description || res.exceptionDetails.text}`);
    }
    return res.result?.value;
  };
  await cdp("Page.enable");
  await cdp("Runtime.enable");
  await cdp("Log.enable");
  return { session, chrome, ws, userDataDir, cdp, navigateAndWait, evalPage, errors };
  } catch (err) {
    try { ws?.close(); } catch {}
    await session.close();
    throw err;
  }
}

async function runCdpTests() {
  const chromePath = findChrome();
  if (!chromePath) throw new Error("Headless Chrome binary not found for --cdp run");
  const { server, baseUrl } = await startStaticServer();
  let session, ws;
  const cleanup = async () => {
    try { ws?.close(); } catch {}
    try { server.close(); } catch {}
    try { await session?.close(); } catch {}
  };
  let cdp, navigateAndWait, evalPage, errors;
  try {
    ({ session, ws, cdp, navigateAndWait, evalPage, errors } = await connectCdp(chromePath));
  } catch (err) {
    await cleanup();
    throw err;
  }

  try {
    await cdp("Emulation.setDeviceMetricsOverride", { width: 1280, height: 860, deviceScaleFactor: 1, mobile: false });
    await cdp("Page.addScriptToEvaluateOnNewDocument", {
      source: `(() => {
        window.morrow = {
          on() {},
          removeListener() {},
          invoke: async () => ({ success: true, data: null }),
        };
      })()`,
    });
    await navigateAndWait(`${baseUrl}/renderer/index.html`);
    await evalPage(`new Promise((resolve, reject) => {
      const deadline = Date.now() + 8000;
      const check = () => {
        if (window.morrowTimeline && document.getElementById("timeline-dialog")) return resolve(true);
        if (Date.now() > deadline) return reject(new Error("index.html did not boot in CDP"));
        setTimeout(check, 20);
      };
      check();
    })`);

    await runAssertions(evalPage);

    // Reload a clean page for W3-C CDP telemetry so only a single timeline mount is attached.
    await navigateAndWait(`${baseUrl}/renderer/index.html?w3c=1`);
    await evalPage(`new Promise((resolve, reject) => {
      const deadline = Date.now() + 8000;
      const check = () => {
        if (window.morrowTimeline && document.getElementById("timeline-dialog")) return resolve(true);
        if (Date.now() > deadline) return reject(new Error("index.html did not reboot for W3-C CDP check"));
        setTimeout(check, 20);
      };
      check();
    })`);

    // W3-C Headless Chrome Light & Dark + Reduced-Motion geometry, contrast & SVG telemetry
    const uxReport = await evalPage(`(async () => {
      const wait = (ms = 20) => new Promise((r) => setTimeout(r, ms));
      function parseRgb(str) {
        const m = String(str || "").match(/rgba?\\(\\s*(\\d+)\\s*,\\s*(\\d+)\\s*,\\s*(\\d+)(?:\\s*,\\s*([0-9.]+))?\\s*\\)/i);
        if (!m) return null;
        return [Number(m[1]), Number(m[2]), Number(m[3]), m[4] === undefined ? 1 : Number(m[4])];
      }
      function blend(fg, bg) {
        const a = fg[3];
        if (a >= 1) return [fg[0], fg[1], fg[2]];
        return [0, 1, 2].map((i) => Math.round(fg[i] * a + bg[i] * (1 - a)));
      }
      function effectiveBg(el) {
        const layers = [];
        let cur = el;
        while (cur && cur.nodeType === 1) {
          const c = parseRgb(getComputedStyle(cur).backgroundColor);
          if (c && c[3] > 0) layers.push(c);
          cur = cur.parentElement;
        }
        let rgb = [255, 255, 255];
        for (let i = layers.length - 1; i >= 0; i--) rgb = blend(layers[i], rgb);
        return rgb;
      }
      function lum([r, g, b]) {
        const f = (v) => { const s = v / 255; return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4); };
        return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
      }
      function cr(el) {
        const fg = parseRgb(getComputedStyle(el).color);
        const bg = effectiveBg(el);
        const fgRgb = blend(fg, bg);
        const l1 = lum(fgRgb), l2 = lum(bg);
        return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
      }
      function busyCenterDelta() {
        const dlg = document.getElementById("timeline-dialog").getBoundingClientRect();
        const spin = document.querySelector("#timeline-busy .page-busy-spin").getBoundingClientRect();
        const busy = document.getElementById("timeline-busy").getBoundingClientRect();
        return {
          busyDx: Math.abs((busy.left + busy.width / 2) - (dlg.left + dlg.width / 2)),
          busyDy: Math.abs((busy.top + busy.height / 2) - (dlg.top + dlg.height / 2)),
          spinDx: Math.abs((spin.left + spin.width / 2) - (dlg.left + dlg.width / 2)),
          spinDy: Math.abs((spin.top + spin.height / 2) - (dlg.top + dlg.height / 2)),
          spinW: spin.width,
          spinH: spin.height,
        };
      }

      const { state, api } = ${createScenarioHarness()};
      const tl = window.morrowTimeline.mount({ api });

      // 1. Light mode preflight centre-centre spinner (including scrolled body)
      document.documentElement.dataset.theme = "light";
      delete document.documentElement.dataset.reducedMotion;
      state.holdOpenPrepare = true;
      const pOpen = tl.open({ id: "msg-cdp-1", accountId: "acc-b", subject: "CDP Light Check", from: "b@acc-b.test" });
      await wait(40);
      const body = document.querySelector("#timeline-dialog .dialog-body");
      const lightBusyTop = busyCenterDelta();
      body.scrollTop = 180;
      const lightBusyScrolled = busyCenterDelta();
      const spinAnimNormal = getComputedStyle(document.querySelector("#timeline-busy .page-busy-spin")).animationName;
      document.documentElement.dataset.reducedMotion = "1";
      const spinAnimReduced = getComputedStyle(document.querySelector("#timeline-busy .page-busy-spin")).animationName;
      delete document.documentElement.dataset.reducedMotion;
      state.holdOpenPrepare = false;
      state.openPrepareHolders.shift()();
      await pOpen;
      await wait(30);

      // Header .row.between geometry check
      const hRect = document.getElementById("timeline-heading").getBoundingClientRect();
      const cRect = document.getElementById("timeline-close").getBoundingClientRect();
      const headerRowJustify = getComputedStyle(document.querySelector("#timeline-dialog > .dialog-body > .row.between")).justifyContent;

      // 2. Dark mode disabled button + card + badge WCAG AA contrast (>= 4.5:1)
      document.documentElement.dataset.theme = "dark";
      await wait(20);
      document.getElementById("timeline-mode").value = "case";
      document.getElementById("timeline-mode").dispatchEvent(new Event("change"));
      await wait(40);
      const darkDisabledContrast = {
        generate: cr(document.getElementById("timeline-generate")),
        hint: cr(document.getElementById("timeline-description")),
        status: cr(document.getElementById("timeline-status")),
      };

      // Saved timeline load in Dark mode: centre-centre spinner + rendered case/thread cards
      state.holdGet = true;
      document.querySelector("#timeline-saved button").click();
      await wait(40);
      const darkSavedLoadBusy = busyCenterDelta();
      state.holdGet = false;
      state.getHolders.shift()();
      await wait(40);

      const darkResultContrast = {
        exportDisabled: cr(document.getElementById("timeline-export")),
        phaseMain: cr(document.querySelector("#timeline-result .timeline-phase[data-phase='main']")),
        phaseBg: cr(document.querySelector("#timeline-result .timeline-phase[data-phase='background']")),
        caseItemText: cr(document.querySelector("#timeline-result .timeline-case-item p")),
        eventSummary: cr(document.querySelector("#timeline-result .timeline-event .timeline-summary")),
        status: cr(document.getElementById("timeline-status")),
      };
      const renderedSvgs = [...document.querySelectorAll("#timeline-dialog svg")].filter((s) => s.getBoundingClientRect().width > 0).length;

      document.getElementById("timeline-close").click();
      await wait(260);
      return {
        lightBusyTop,
        lightBusyScrolled,
        spinAnimNormal,
        spinAnimReduced,
        headerGap: cRect.left - hRect.right,
        headerRowJustify,
        darkDisabledContrast,
        darkSavedLoadBusy,
        darkResultContrast,
        renderedSvgs,
      };
    })()`);

    assert.ok(uxReport.lightBusyTop.busyDx <= 2 && uxReport.lightBusyTop.busyDy <= 2, `Preflight busy overlay not centred: ${JSON.stringify(uxReport.lightBusyTop)}`);
    assert.ok(uxReport.lightBusyScrolled.busyDx <= 2 && uxReport.lightBusyScrolled.busyDy <= 2, `Scrolled preflight busy overlay drifted: ${JSON.stringify(uxReport.lightBusyScrolled)}`);
    assert.ok(uxReport.lightBusyTop.spinDx <= 2 && uxReport.lightBusyTop.spinDy <= 20, `Preflight spinner not centred: ${JSON.stringify(uxReport.lightBusyTop)}`);
    assert.ok(uxReport.darkSavedLoadBusy.busyDx <= 2 && uxReport.darkSavedLoadBusy.busyDy <= 2, `Dark saved-load busy overlay not centred: ${JSON.stringify(uxReport.darkSavedLoadBusy)}`);
    assert.equal(uxReport.spinAnimNormal, "timeline-spin", "Normal motion must animate timeline-spin");
    assert.equal(uxReport.spinAnimReduced, "none", "data-reduced-motion=1 must halt timeline-spin");
    assert.equal(uxReport.headerRowJustify, "space-between", "#timeline-dialog .row.between must space-between header & close");
    assert.ok(uxReport.headerGap > 100, `Timeline heading and Cancel button smashed together (gap=${uxReport.headerGap}px)`);
    assert.ok(uxReport.renderedSvgs >= 8, `Expected >= 8 visible .ico SVGs in rendered timeline dialog, got ${uxReport.renderedSvgs}`);
    for (const [label, ratio] of Object.entries({ ...uxReport.darkDisabledContrast, ...uxReport.darkResultContrast })) {
      assert.ok(ratio >= 4.5, `Dark mode WCAG AA contrast failed for ${label}: ${ratio.toFixed(2)}:1 < 4.5:1`);
    }

    assert.deepEqual(errors, [], `Unexpected Chromium console/runtime errors: ${errors.join("; ")}`);
    console.log("cdp-r14-w3a-timeline-ui-leak-fixes-ok (Chromium Light+Dark+ReducedMotion verified)");
  } finally {
    await cleanup();
  }
}

async function main() {
  if (process.argv.includes("--cdp")) {
    await runOfflineTests();
    await runCdpTests();
  } else {
    await runOfflineTests();
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
