const assert = (condition, message) => { if (!condition) throw new Error(message); };
const wait = async (predicate, message, steps = 400) => {
  for (let i = 0; i < steps; i++) {
    const value = await predicate();
    if (value) return value;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error(typeof message === "function" ? message() : message);
};
const rejection = (channel, payload) => morrow.invoke(channel, payload).then(
  () => "", error => error.message,
);

if (location.search === "?role=reader") {
  const seed = await morrow.pullReaderSeed();
  assert(seed?.accountId === "syn-live" && seed?.messageId === "msg-1", "Live Reader seed mismatch");
  const opened = await morrow.invoke("mail:openEmail", { accountId: "syn-live", emailId: "msg-1" });
  assert(opened?.success === true && opened.data?.email?.subject?.includes("Quarterly Invoice") &&
    opened.data?.isThread === false && opened.data?.threadMessages?.length === 0,
    "Live Reader openEmail or thread isolation failed");
  assert(await rejection("mail:openEmail", { accountId: "syn-live", emailId: "msg-2" }) === "Unknown message",
    "Reader allowed cross-seed openEmail");
  assert(await rejection("mail:prepareSummary", { reqId: "r-x", accountId: "syn-live", emailId: "msg-2", bodyEpoch: 0 }) === "Unknown message",
    "Reader allowed cross-seed prepareSummary");
  assert(await rejection("reader:copyLocalMessageLink", { accountId: "syn-live", messageId: "msg-2" }) === "Unknown message",
    "Reader allowed cross-seed copyLocalMessageLink");
  assert(await rejection("config:setTheme", "light") === "Unsupported channel", "Reader admitted settings write");
  assert(await rejection("mail:send", {}) === "Unsupported channel", "Reader admitted mail:send");

  const zipPreview = await morrow.invoke("mail:previewAttachmentData", {
    accountId: "syn-live",
    emailId: "msg-1",
    attachmentId: "att-zip",
    filename: "bundle.zip",
  });
  assert(zipPreview?.success === true && zipPreview.data?.type === "zip" &&
    zipPreview.data?.entries?.[0]?.name === "hello.txt", "Live Reader ZIP directory preview failed");

  const spoofedLink = await morrow.invoke("reader:copyLocalMessageLink", {
    accountId: "syn-live", messageId: "msg-1", proof: "a1".repeat(32),
  });
  assert(spoofedLink?.ok === false, "Reader accepted untrusted caller proof");
  const staleLink = await morrow.invoke("reader:copyLocalMessageLink", {
    accountId: "syn-live", messageId: "msg-1", bodyEpoch: 1,
  });
  assert(staleLink?.ok === false, "Reader accepted stale bodyEpoch local link");
  const goodLink = await morrow.invoke("reader:copyLocalMessageLink", {
    accountId: "syn-live",
    messageId: "msg-1",
    bodyEpoch: 0,
  });
  assert(goodLink?.ok === true && Object.keys(goodLink).length === 1,
    "Reader copyLocalMessageLink must return strictly { ok: true }");
  await morrow.invoke("reader:clearLocalMessageLink");
  return "Live Reader passed";
}

if (location.search === "?role=compose") {
  const seed = await morrow.pullComposeSeed();
  assert(seed?.subject === "Live Compose Assist", "Live Compose seed mismatch");
  await wait(() => document.documentElement.dataset.window === "compose" &&
    document.querySelector("#compose")?.open && !state.composeInitializing,
    "Live Compose dialog did not open");
  assert(await rejection("config:setTheme", "light") === "Unsupported channel", "Compose admitted settings write");

  const emptySel = await morrow.invoke("compose:translateSelection", {
    action: "prepare", text: "   ", source: "auto", target: "en",
  });
  assert(emptySel?.ok === false && emptySel.message.includes("1–3,000"), "Compose translateSelection allowed blank text");

  const sameLang = await morrow.invoke("compose:translateSelection", {
    action: "prepare", text: "Hello world", source: "en", target: "en",
  });
  assert(sameLang?.ok === false && sameLang.message.includes("different target language"), "Compose translateSelection allowed same language");

  const validSel = await morrow.invoke("compose:translateSelection", {
    action: "prepare", text: "Hello world", source: "auto", target: "zh-Hant",
  });
  assert(validSel?.ok === false && validSel.message === "Set up a saved AI connection first." && validSel.validatedTarget === "zh-Hant",
    "Compose translateSelection boundary mismatch");

  const largeSel = await morrow.invoke("compose:translateSelection", {
    action: "prepare", text: "x".repeat(4500), source: "auto", target: "en",
  });
  assert(largeSel?.ok === false && largeSel.message.includes("1–3,000"), "Compose >4KB translateSelection failed");

  const draftEvents = [];
  const offDraft = morrow.on("aiDraftWrite:event", event => draftEvents.push(event));
  const badDraft = await morrow.invoke("aiDraftWrite:start", { reqId: "compose-bad", body: { mode: "reply" } });
  assert(badDraft?.success === false && badDraft.error?.code === "invalid-draft-body", "Compose draft validation failed");

  const okDraft = await morrow.invoke("aiDraftWrite:start", {
    reqId: "compose-1",
    body: { mode: "custom", user_prompt: "Confirm invoice #42. " + "x".repeat(5000) },
  });
  assert(okDraft?.success === true && okDraft.data?.reqId === "compose-1", "Compose >4KB draft start failed");
  const cancelDraft = await morrow.invoke("aiDraftWrite:cancel", { reqId: "compose-1" });
  assert(cancelDraft?.success === true && cancelDraft.cancelled === true, "Compose draft cancel failed");
  await wait(() => draftEvents.some(e => e.reqId === "compose-1" && e.type === "error"), "Compose draft cancel event missing");
  offDraft();

  morrow.on("compose:requestClose", () => {
    morrow.allowComposeClose();
  });
  await morrow.setComposeTitle("Live Compose Ready");
  return "Live Compose passed";
}

if (location.search === "?role=translate") {
  const snap = await morrow.pullTranslateSeed();
  assert(snap?.reqId === "live-tr-win", "Live Translate seed mismatch");
  return "Live Translate passed";
}

// Main window checks
assert(document.title === "Morrow Mail", "Expected real renderer");
await wait(() => typeof notificationShellReady !== "undefined" && notificationShellReady, "Renderer did not boot");

// 1. Settings read/write + validation (desktop-runtime)
assert(await morrow.invoke("config:getTheme") === "light", "Initial theme mismatch");
assert(await morrow.invoke("morrow:configGetTimeFormat") === "24h", "Initial timeFormat mismatch");
assert(await morrow.invoke("config:setTheme", "dark") === "dark", "setTheme failed");
assert(await morrow.invoke("morrow:configSetAccent", "#112233") === "#112233", "setAccent failed");
assert(await morrow.invoke("morrow:configSetUndoSendDelaySeconds", 15) === 15, "setUndoSendDelaySeconds failed");
assert(await morrow.invoke("morrow:configSetTranslateTargetLanguage", "Japanese") === "ja", "setTranslateTargetLanguage failed");
assert(await morrow.invoke("morrow:configSetChangelogSeen", "2.4.1") === "2.4.1", "setChangelogSeen failed");
const sec01String = "a\u2028b\u2029c</script><tag>&amp;";
const sec01Onboarding = await morrow.invoke("morrow:configSetOnboarding", {
  status: "active", step: 1, accountId: sec01String,
});
assert(sec01Onboarding?.accountId === sec01String, "SEC-01 onboarding round-trip corrupted separators/HTML");
assert(await rejection("config:setTheme", "neon") === "Theme must be light or dark", "Invalid theme admitted");
assert(await rejection("morrow:configSetUndoSendDelaySeconds", 99) === "Undo send delay must be 0 to 30 seconds", "Invalid undo delay admitted");
assert(await rejection("morrow:configSetChangelogSeen", "1.2") === "Changelog version must look like 1.2.3", "Invalid changelogSeen semver admitted");

// 2. Window state save + placement (desktop-runtime)
const placement = await morrow.invoke("live:smokeWindowAction", {
  action: "saveMainBounds", width: 1040, height: 710,
});
assert(placement?.bounds?.width === 1040 && placement?.bounds?.height === 710, "Saved main window bounds did not round-trip");

// 3. SQLite/FTS synthetic mailbox list, search, openEmail, readCachedBody, templates, bot status, error envelopes
const accounts = await morrow.invoke("mail:listAccounts");
assert(accounts?.success === true && accounts.data?.length === 2, "Live accounts list mismatch");

const inbox = await morrow.invoke("mail:listFromCache", { accountId: "syn-live", folderId: "INBOX" });
assert(inbox?.success === true && inbox.data?.total === 2 && inbox.data?.emails?.length === 2, "Live inbox list mismatch");

const badFolder = await morrow.invoke("mail:listFromCache", { accountId: "syn-live", folderId: "NOPE" });
assert(badFolder?.success === false && badFolder.error?.code === "unknown_folder" &&
  badFolder.error.status === 0 && badFolder.error.retryable === false, "Unknown folder error envelope mismatch");

const ftsHits = await morrow.invoke("mail:searchLocal", {
  query: "東京",
  accountId: "syn-live",
  filterToMe: true,
  dateFrom: "2026-07-01",
  dateThrough: "2026-07-31",
});
assert(ftsHits?.success === true && ftsHits.data?.length === 1 && ftsHits.data[0].id === "msg-1",
  "SQLite/FTS filtered search mismatch");

const badScope = await morrow.invoke("mail:searchLocal", { query: "invoice", accountId: "missing" });
assert(badScope?.success === false && badScope.error?.code === "search_scope", "Search scope error envelope mismatch");

const badDate = await morrow.invoke("mail:searchLocal", { query: "invoice", accountId: "syn-live", dateFrom: "2026-02-30" });
assert(badDate?.success === false && badDate.error?.code === "search_date", "Search date error envelope mismatch");

const opened = await morrow.invoke("mail:openEmail", { accountId: "syn-live", emailId: "msg-1" });
assert(opened?.success === true && opened.data?.isThread === true && opened.data?.threadMessages?.length === 2,
  "Live openEmail thread mismatch");

const staleEpoch = await morrow.invoke("mail:readCachedBody", { accountId: "syn-live", emailId: "msg-1", bodyEpoch: 1 });
assert(staleEpoch?.success === false && staleEpoch.error?.code === "message_changed", "Stale bodyEpoch error envelope mismatch");

const tpls = await morrow.invoke("mail:listTemplates", { accountId: "syn-live" });
assert(tpls?.success === true && tpls.data?.length === 1 && tpls.data[0].name === "Greeting", "Live templates snapshot mismatch");
const badTpl = await morrow.invoke("mail:listTemplates", { accountId: "unknown" });
assert(badTpl?.success === false && badTpl.error?.code === "template_mailbox", "Templates unknown mailbox error envelope mismatch");

const botStatus = await morrow.invoke("bot:getAccess");
assert(botStatus?.success === true && botStatus.data?.enabled === false && Array.isArray(botStatus.data.grants) && botStatus.data.grants.length === 0 &&
  botStatus.data.accounts?.length === 2, "Read-only bot status mismatch");

// 4. Compose-assist: translateStart/Cancel + prepareSummary/summarizeEmail/cancelSummary
const translateEvents = [];
const offTr = morrow.on("mail:translate:event", event => translateEvents.push(event));
const badTrLang = await morrow.invoke("mail:translateStart", { reqId: "tr-bad", targetLanguage: "klingon", nodes: [] });
assert(badTrLang?.success === false && badTrLang.error?.code === "translate-language", "Bad translate language error envelope mismatch");

const startedTr = await morrow.invoke("mail:translateStart", {
  reqId: "tr-live",
  targetLanguage: "en",
  nodes: [{ node_id: "n1", text: "你好世界 " + "a".repeat(5000) }],
});
assert(startedTr?.success === true && startedTr.data?.batches >= 1 && startedTr.data?.pieces >= 1, "mail:translateStart >4KB failed");
const cancelledTr = await morrow.invoke("mail:translateCancel", { reqId: "tr-live" });
assert(cancelledTr?.success === true && cancelledTr.cancelled === true, "mail:translateCancel failed");
await wait(() => translateEvents.some(e => e.reqId === "tr-live" && e.type === "error"), "Translate cancel event missing");
const sec01TrReqId = "tr-sec01-\u2028\u2029</script>&>";
const startedSec01Tr = await morrow.invoke("mail:translateStart", {
  reqId: sec01TrReqId, targetLanguage: "en", nodes: [{ node_id: "n1", text: "Hello" }],
});
assert(startedSec01Tr?.success === true && startedSec01Tr.data?.reqId === sec01TrReqId, "SEC-01 translateStart failed");
const cancelledSec01Tr = await morrow.invoke("mail:translateCancel", { reqId: sec01TrReqId });
assert(cancelledSec01Tr?.success === true && cancelledSec01Tr.cancelled === true, "SEC-01 translateCancel failed");
await wait(() => translateEvents.some(e => e.reqId === sec01TrReqId && e.type === "error"), "SEC-01 translate cancel event missing");
offTr();

const noContentSummary = await morrow.invoke("mail:prepareSummary", {
  reqId: "sum-empty", accountId: "syn-live", emailId: "msg-3", bodyEpoch: 0,
});
assert(noContentSummary?.success === false && noContentSummary.error?.code === "summary-no-content",
  "Empty message summary should return summary-no-content");

const preparedSummary = await morrow.invoke("mail:prepareSummary", {
  reqId: "sum-1", accountId: "syn-live", emailId: "msg-1", bodyEpoch: 0,
});
assert(preparedSummary?.success === true && typeof preparedSummary.data?.planId === "string" && preparedSummary.data.characters > 0,
  "mail:prepareSummary failed");
const aiBlocked = await morrow.invoke("mail:summarizeEmail", {
  planId: preparedSummary.data.planId, reqId: "sum-1", accountId: "syn-live", emailId: "msg-1", bodyEpoch: 0, scope: "full",
});
assert(aiBlocked?.success === false && aiBlocked.error?.code === "ai-unconfigured", "Summary AI boundary mismatch");
const cancelSum = await morrow.invoke("mail:cancelSummary", { reqId: "sum-1" });
assert(cancelSum?.success === true && cancelSum.data === true, "mail:cancelSummary failed");

// 5. Open Compose window and exercise compose-assist + close
const composeWin = await morrow.openComposeWindow({ title: "Live Compose", subject: "Live Compose Assist", body: "Draft" });
assert(composeWin?.ok === true && Number.isSafeInteger(composeWin.id), "Failed to open Compose window");
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: composeWin.id })) === "Live Compose Ready — Morrow Mail",
  "Compose window did not become ready");
await morrow.invoke("compose:smokeWindow", { id: composeWin.id, close: true });
await wait(async () => (await morrow.invoke("compose:smokeWindow", { id: composeWin.id })) === null,
  "Compose window did not close");

// 6. Open Reader window (ZIP preview + local link) and inert Receipt PDF HTML + script-disabled WebView2 render + WebView2 preview
const receiptHtml = await morrow.invoke("live:smokeWindowAction", {
  action: "prepareReceiptHtml", accountId: "syn-live", emailId: "msg-1", presentation: "plain",
});
assert(typeof receiptHtml?.html === "string" && receiptHtml.html.includes("Quarterly Invoice"),
  "Live inert receipt HTML generation failed");
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.renderLoaded === true,
  "Script-disabled receipt render WebView2 did not finish loading");

const renderScriptCheck = await morrow.invoke("live:smokeWindowAction", {
  action: "checkReceiptRenderScriptDisabled",
});
assert(renderScriptCheck === true, "Failed to open script-disabled receipt render check");
const renderState = await wait(async () => {
  const state = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return state?.renderLoaded === true ? state : null;
}, "Script-disabled receipt render check did not finish");
assert(renderState.renderScriptBlocked === true,
  `Receipt render WebView2 executed JavaScript unexpectedly (rawProbe=${JSON.stringify(renderState.renderRawProbe)}, probeError=${JSON.stringify(renderState.renderProbeError)}, sawExecutedTitle=${renderState.renderSawExecutedTitle})`);

const openedReader = await morrow.openReaderWindow({ accountId: "syn-live", messageId: "msg-1" });
assert(openedReader?.ok === true, "Failed to open Reader window");
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 1,
  "Live Reader smoke did not complete", 320);

// 6b. SEC-03 AEAD MemoryClipboardSink, tamper rejection, keepUnread link open, single-instance loopback & #1063/#1064 sandbox
const mintedLink = await morrow.invoke("live:smokeWindowAction", { action: "readSmokeClipboard" });
assert(typeof mintedLink === "string" && mintedLink.startsWith("morrow-message://open/v1/"),
  "MemoryClipboardSink did not receive minted AEAD link");
const token = mintedLink.slice("morrow-message://open/v1/".length);
const flipped = (token.at(-3) === "A" ? "B" : "A");
const tamperedLink = "morrow-message://open/v1/" + token.slice(0, -3) + flipped + token.slice(-2);
const rejectedOpen = await morrow.invoke("live:smokeWindowAction", { action: "openMessageLink", link: tamperedLink });
assert(rejectedOpen?.ok === false && rejectedOpen.message === "That local message link is unavailable.",
  "Tampered local message link was not rejected");
const reopenedByLink = await morrow.openReaderWindow({ link: mintedLink, keepUnread: true });
assert(reopenedByLink?.ok === true, "Failed to open Reader via AEAD local message link");
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 2,
  "AEAD local message link Reader smoke did not complete", 320);

const inst = await morrow.invoke("live:smokeWindowAction", { action: "instanceState" });
assert(inst?.bound === true && Number.isInteger(inst.port) && inst.port > 0 && inst.hasBearerToken === true,
  "Single-instance loopback listener was not active");

const sandbox = await morrow.invoke("live:smokeWindowAction", { action: "sandboxStatus" });
assert(sandbox?.secrets?.mode === "memory" && sandbox?.secrets?.defaultAppDataSecretsForbidden === true,
  "Sandboxed secrets store boundary mismatch");
assert(sandbox?.updater?.recovery?.[0]?.recovered === true,
  "Startup journal.json interrupted swap recovery did not run");

const updStates = [];
const updPrepares = [];
const updResumes = [];
const offUpdState = morrow.on("host:updateState", s => updStates.push(s));
const offUpdPrep = morrow.on("host:updatePrepareForInstall", p => updPrepares.push(p));
const offUpdRes = morrow.on("host:updateResume", r => updResumes.push(r));
const initialUpd = await morrow.invoke("host:updateGetState");
assert(initialUpd?.platform === "win32" && initialUpd?.recovery?.[0]?.recovered === true,
  "host:updateGetState mismatch");
const checkedUpd = await morrow.invoke("host:updateCheck");
assert(typeof checkedUpd?.lastCheckedAt === "string", "host:updateCheck mismatch");
await morrow.invoke("host:updateManual");
morrow.reportUpdateReady();
await morrow.invoke("live:smokeWindowAction", { action: "seedUpdateQuiescence" });
const installUpd = await morrow.invoke("host:updateInstall");
assert(installUpd?.installing === true, "host:updateInstall did not enter quiescence gate");
await wait(() => {
  assert(updPrepares.length <= 1, `host:updatePrepareForInstall duplicate delivery: count=${updPrepares.length}`);
  return updPrepares.length === 1 && typeof updPrepares[0]?.nonce === "string";
}, () => `host:updatePrepareForInstall event mismatch (count=${updPrepares.length})`);
morrow.replyUpdatePreparation({ nonce: updPrepares[0].nonce, ok: false });
await wait(() => {
  assert(updResumes.length <= 1, `host:updateResume duplicate delivery: count=${updResumes.length}`);
  return updResumes.length === 1 && updResumes[0]?.nonce === updPrepares[0].nonce;
}, () => `host:updateResume event mismatch (count=${updResumes.length})`);
await wait(() => updStates.some(s => s.installing === false && typeof s.error === "string"),
  "host:updateState error transition missing");
offUpdState();
offUpdPrep();
offUpdRes();

const preview = payload => morrow.invoke("receipt-pdf:smokeWindow", payload);
const pdfId = await preview({ open: true });
assert(Number.isSafeInteger(pdfId), "Live Receipt PDF window did not open");
await wait(async () => await preview({ id: pdfId }) === true, "Live Receipt PDF preview did not become ready");
await preview({ id: pdfId, exercise: true });
await wait(async () => await preview({ id: pdfId }) === null, "Live Receipt PDF preview did not close");

// 6c. W2-0 parity: 15 dedicated methods + 6 system channels + >4KB copyAsTable
for (const method of [
  "reportUpdateReady", "replyUpdatePreparation", "replyQuitScheduledShown", "replyQuitScheduled",
  "openComposeWindow", "pullComposeSeed", "setComposeTitle", "allowComposeClose",
  "openTranslateWindow", "pullTranslateSeed", "reportTranslate",
  "openReaderWindow", "openEmailForReader", "pullReaderSeed", "arrangeReaderPair",
]) {
  assert(typeof morrow[method] === "function", `Missing dedicated renderer method: ${method}`);
}
const arrangedPair = await morrow.arrangeReaderPair();
assert(arrangedPair?.ok === false, "reader:arrangePair should fail gracefully without two readers");
const debugLog = await morrow.invoke("host:getDebugLog", { limit: 50 });
assert(debugLog?.success === true && Array.isArray(debugLog.data?.lines), "host:getDebugLog failed");
const copiedTable = await morrow.invoke("mail-list:copyAsTable", [{
  from: "Alice <alice@example.invalid>",
  subject: "=SUM(1,2) " + "x".repeat(5000),
  received: "2026-07-10T10:00:00Z",
  link: { accountId: "syn-live", messageId: "msg-1", bodyEpoch: 0 },
}]);
assert(copiedTable?.ok === true && copiedTable.count === 1, "mail-list:copyAsTable >4KB failed");
const checklistAdd = await morrow.invoke("reader:privateChecklist", {
  accountId: "syn-live", messageId: "msg-1", bodyEpoch: 0, action: "add", text: "Check invoice total",
});
assert(checklistAdd?.ok === true && checklistAdd.items?.length === 1, "reader:privateChecklist add failed");

// 6d. WIN-DLG-S1: queueConfirm fail-closed unsubscribe, queueNativePanel, 32-LRU reveal & external open extension downgrade
const unsubDefaultBlocked = await morrow.invoke("mail:unsubscribe", {
  accountId: "syn-live", emailId: "msg-2", confirmed: true,
});
assert(
  unsubDefaultBlocked?.success === true && unsubDefaultBlocked.data?.status === "cancelled",
  `Empty confirm queue must fail closed even if renderer passed confirmed=true: ${JSON.stringify(unsubDefaultBlocked)}`,
);
await morrow.invoke("live:smokeWindowAction", { action: "queueConfirm", result: false });
const unsubQueueFalse = await morrow.invoke("mail:unsubscribe", {
  accountId: "syn-live", emailId: "msg-2", confirmed: true,
});
assert(
  unsubQueueFalse?.success === true && unsubQueueFalse.data?.status === "cancelled",
  `Queued false confirm must overwrite renderer confirmed=true: ${JSON.stringify(unsubQueueFalse)}`,
);
await morrow.invoke("live:smokeWindowAction", { action: "queueConfirm", result: true });
const unsubQueueTrue = await morrow.invoke("mail:unsubscribe", {
  accountId: "syn-live", emailId: "msg-2",
});
assert(
  unsubQueueTrue?.success === true
    && unsubQueueTrue.data?.status === "draft"
    && unsubQueueTrue.data?.draft?.to === "leave@example.invalid",
  `Queued true confirm did not return mailto fallback draft: ${JSON.stringify(unsubQueueTrue)}`,
);

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", cancelled: true });
const cancelledMbox = await morrow.invoke("mail:mboxPick");
assert(
  cancelledMbox?.success === true && cancelledMbox.data?.cancelled === true,
  `Simulated cancelled mail:mboxPick failed: ${JSON.stringify(cancelledMbox)}`,
);

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", path: "relative/unsafe.txt" });
const debugExportRejected = await morrow.invoke("host:getDebugLog", {
  action: "export", filename: "morrow-debug-log.txt", content: "smoke debug log",
});
assert(
  debugExportRejected?.success === false && debugExportRejected.error?.code === "invalid",
  `Unsafe host:getDebugLog path was not rejected: ${JSON.stringify(debugExportRejected)}`,
);

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", path: "relative/unsafe-timeline.md" });
const timelineBypassRejected = await morrow.invoke("timeline:export", {
  id: "00000000-0000-4000-8000-000000000001",
  revision: 1,
  format: "markdown",
  confirmed: true,
  targetPath: "relative/should-be-ignored-by-shell.md",
});
assert(
  timelineBypassRejected?.success === false && timelineBypassRejected.error?.code === "invalid",
  `Windows timeline:export with pre-filled targetPath bypassed Save panel queue: ${JSON.stringify(timelineBypassRejected)}`,
);

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", scratchFilename: "saved-notes.txt" });
const downloaded = await morrow.invoke("mail:downloadAttachment", {
  accountId: "syn-live",
  emailId: "msg-2",
  attachmentId: "att-txt",
  filename: "notes.txt",
  renameStem: "saved-notes",
});
assert(
  downloaded?.success === true
    && typeof downloaded.data?.savedLocation?.token === "string"
    && typeof downloaded.data?.path === "string"
    && downloaded.data.path.endsWith("saved-notes.txt"),
  `mail:downloadAttachment failed: ${JSON.stringify(downloaded)}`,
);

const revealed = await morrow.invoke("mail:revealSavedAttachment", {
  token: downloaded.data.savedLocation.token,
});
assert(
  revealed?.success === true && revealed.data?.revealed === true,
  `mail:revealSavedAttachment failed: ${JSON.stringify(revealed)}`,
);
const revealAction = await morrow.invoke("live:smokeWindowAction", { action: "lastShellAction" });
assert(
  revealAction?.channel === "mail:revealSavedAttachment"
    && revealAction.kind === "selectInFolder"
    && revealAction.downgradedToSelect === true
    && typeof revealAction.path === "string"
    && revealAction.path.endsWith("saved-notes.txt"),
  `Unexpected reveal shell action: ${JSON.stringify(revealAction)}`,
);

const openedTxt = await morrow.invoke("mail:openAttachmentExternally", {
  accountId: "syn-live",
  emailId: "msg-2",
  attachmentId: "att-txt",
  filename: "notes.txt",
});
assert(openedTxt?.success === true && typeof openedTxt.data?.path === "string",
  `Safe .txt openAttachmentExternally failed: ${JSON.stringify(openedTxt)}`);
const txtAction = await morrow.invoke("live:smokeWindowAction", { action: "lastShellAction" });
assert(
  txtAction?.channel === "mail:openAttachmentExternally"
    && txtAction.kind === "launchFile"
    && txtAction.downgradedToSelect === false
    && typeof txtAction.path === "string"
    && txtAction.path.endsWith(".txt"),
  `Safe .txt should launch file directly: ${JSON.stringify(txtAction)}`,
);

for (const [attId, filename] of [["att-bat", "script.bat"], ["att-lnk", "shortcut.lnk"]]) {
  const openedDangerous = await morrow.invoke("mail:openAttachmentExternally", {
    accountId: "syn-live",
    emailId: "msg-2",
    attachmentId: attId,
    filename,
  });
  assert(
    openedDangerous?.success === true && typeof openedDangerous.data?.path === "string",
    `Dangerous ${filename} openAttachmentExternally failed: ${JSON.stringify(openedDangerous)}`,
  );
  const dangerousAction = await morrow.invoke("live:smokeWindowAction", { action: "lastShellAction" });
  assert(
    dangerousAction?.channel === "mail:openAttachmentExternally"
      && dangerousAction.kind === "selectInFolder"
      && dangerousAction.downgradedToSelect === true
      && typeof dangerousAction.path === "string"
      && dangerousAction.path.endsWith(filename),
    `Dangerous ${filename} must downgrade to folder selection: ${JSON.stringify(dangerousAction)}`,
  );
}

await morrow.invoke("live:smokeWindowAction", { action: "queueNativePanel", scratchFilename: "saved-notes-2.txt" });
const downloadedForFail = await morrow.invoke("mail:downloadAttachment", {
  accountId: "syn-live",
  emailId: "msg-2",
  attachmentId: "att-txt",
  filename: "notes.txt",
  renameStem: "saved-notes-2",
});
assert(
  downloadedForFail?.success === true && typeof downloadedForFail.data?.savedLocation?.token === "string",
  `Second mail:downloadAttachment failed: ${JSON.stringify(downloadedForFail)}`,
);
await morrow.invoke("live:smokeWindowAction", { action: "failNextShellAction" });
const revealFail = await morrow.invoke("mail:revealSavedAttachment", {
  token: downloadedForFail.data.savedLocation.token,
});
assert(
  revealFail?.success === false && revealFail.error?.code === "invalid",
  `mail:revealSavedAttachment did not fail closed on reveal failure: ${JSON.stringify(revealFail)}`,
);

await morrow.invoke("live:smokeWindowAction", { action: "failNextShellAction" });
const openFail = await morrow.invoke("mail:openAttachmentExternally", {
  accountId: "syn-live",
  emailId: "msg-2",
  attachmentId: "att-txt",
  filename: "notes.txt",
});
assert(
  openFail?.success === false && openFail.error?.code === "invalid",
  `mail:openAttachmentExternally did not fail closed on launch failure: ${JSON.stringify(openFail)}`,
);

// 7. Unknown channels remain rejected, and credential / destructive boundaries fail closed
for (const [channel, payload] of [
  ["mail:doesNotExist", {}],
  ["receipt-pdf:save", {}],
  ["host:updatePrepared", {}],
]) {
  assert(await rejection(channel, payload) === "Unsupported channel", `Unsupported channel leaked: ${channel}`);
}

const assertFailClosedOrUnwired = async (channel, payload) => {
  try {
    const res = await morrow.invoke(channel, payload);
    assert(
      res && (res.success === false || res.ok === false),
      `Credential/destructive boundary did not fail closed: ${channel}`,
    );
  } catch (error) {
    assert(String(error?.message ?? error) === "Unsupported channel", `Unexpected error on ${channel}: ${error?.message ?? error}`);
  }
};

for (const [channel, payload] of [
  ["mail:connectImapSmtp", {}],
  ["mail:addAccount", {}],
  ["mail:listFromNetwork", { accountId: "syn-live", folderId: "INBOX" }],
  ["mail:send", {}],
  ["mail:delete", {}],
  ["host:aiTest", {}],
  ["bot:mintGrant", {}],
]) {
  await assertFailClosedOrUnwired(channel, payload);
}

try {
  const oauth = await morrow.invoke("mail:oauthStatus", {});
  const text = JSON.stringify(oauth);
  assert(
    oauth && typeof oauth.success === "boolean" && !/refresh_token|access_token|client_secret/i.test(text),
    "mail:oauthStatus leaked credential material or invalid envelope",
  );
} catch (error) {
  assert(String(error?.message ?? error) === "Unsupported channel", `Unexpected error on mail:oauthStatus: ${error?.message ?? error}`);
}

return "Live non-credential Rust IPC handlers passed in WebView2";
