// Regression checks for R14-W3a renderer/timeline.js P1 fixes:
// 1. Cross-account switch -> Timeline open() / Case mode prepare failure must not leak previous account's #timeline-selection / #timeline-candidates DOM.
// 2. Closing and reopening Timeline during starting/cancelling must restore #timeline-form.hidden = false on cancelled/failed without breaking displayed saved results.
//
// Run offline JSDOM checks: node scripts/check-r14-w3a-timeline-ui-leak-fixes.js
// Run live Headless Chrome CDP checks: node scripts/check-r14-w3a-timeline-ui-leak-fixes.js --cdp
"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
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
      failOpenPrepare: false,
      holdCasePrepare: false,
      failCasePrepare: false,
      casePrepareHolders: [],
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
            coverage: { included_message_count: 1, selected_message_count: 1, omitted_message_count: 0 },
            events: [
              {
                occurred_at: "2026-12-16T00:00:00Z",
                date_source: "Header Date",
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
          return {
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
          if (!doc) return { success: false, error: { code: "timeline-not-found" } };
          return { success: true, data: doc };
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
}

async function runOfflineTests() {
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
  const candidates = [
    process.env.CHROME_PATH,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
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
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "morrow-r14w3a-cdp-"));
  const chrome = spawn(chromePath, [
    "--headless=new",
    "--disable-gpu",
    "--no-sandbox",
    "--remote-debugging-port=0",
    `--user-data-dir=${userDataDir}`,
    "about:blank",
  ], { stdio: ["ignore", "pipe", "pipe"] });

  const wsUrl = await new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("Chrome DevTools startup timed out")), 15000);
    let stderr = "";
    chrome.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timeout);
        resolve(match[1]);
      }
    });
    chrome.on("exit", (code) => {
      clearTimeout(timeout);
      reject(new Error(`Chrome exited early (${code}): ${stderr}`));
    });
  });

  const targetRes = await fetch(`${wsUrl.replace(/^ws:/, "http:").replace(/\/devtools\/browser\/.*$/, "")}/json/new?about:blank`, { method: "PUT" });
  const target = await targetRes.json();
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  const errors = [];
  ws.addEventListener("message", (event) => {
    const msg = JSON.parse(event.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) reject(new Error(msg.error.message || JSON.stringify(msg.error)));
      else resolve(msg.result);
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
  return { chrome, ws, userDataDir, cdp, evalPage, errors };
}

async function runCdpTests() {
  const chromePath = findChrome();
  if (!chromePath) throw new Error("Headless Chrome binary not found for --cdp run");
  const { server, baseUrl } = await startStaticServer();
  const { chrome, ws, userDataDir, cdp, evalPage, errors } = await connectCdp(chromePath);
  const cleanup = () => {
    try { ws.close(); } catch {}
    try { chrome.kill("SIGKILL"); } catch {}
    try { server.close(); } catch {}
    try { fs.rmSync(userDataDir, { recursive: true, force: true }); } catch {}
  };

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
    await cdp("Page.navigate", { url: `${baseUrl}/renderer/index.html` });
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
    assert.deepEqual(errors, [], `Unexpected Chromium console/runtime errors: ${errors.join("; ")}`);
    console.log("cdp-r14-w3a-timeline-ui-leak-fixes-ok (Chromium verified)");
  } finally {
    cleanup();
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
