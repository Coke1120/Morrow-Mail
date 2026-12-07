const assert = (condition, message) => { if (!condition) throw new Error(message); };
const wait = async (predicate, message, steps = 240) => {
  for (let i = 0; i < steps; i++) {
    const value = await predicate();
    if (value) return value;
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw new Error(message);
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
  assert(
    goodLink?.ok === true && Object.keys(goodLink).length === 1,
    "Reader copyLocalMessageLink must return strictly { ok: true }",
  );
  const smokeCopied = await morrow.invoke("live:smokeWindowAction", { action: "readClipboard" });
  assert(
    typeof smokeCopied === "string" && smokeCopied.startsWith("morrow-message://open/v1/"),
    "Reader failed host-derived local link AEAD sealing/validation in smoke clipboard",
  );
  assert(
    await rejection("reader:copyLocalMessageLink", {
      accountId: "syn-live",
      messageId: "msg-1",
      link: smokeCopied,
    }) === "Unknown message",
    "Reader allowed link parameter on copyLocalMessageLink",
  );
  assert(
    await rejection("reader:open", { link: smokeCopied }) === "Unsupported channel",
    "Reader admitted reader:open",
  );
  await morrow.invoke("reader:clearLocalMessageLink");
  return "Live Reader passed";
}

if (location.search === "?role=compose") {
  const seed = await morrow.pullComposeSeed();
  assert(seed?.subject === "Live Compose Assist", "Live Compose seed mismatch");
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

const bootState = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
if (bootState?.coldStartLinkCount > 0) {
  assert(bootState.pasteboardUnchanged === true, "Cold-start smoke mutated host pasteboard");
  if (bootState.readerOpen) {
    assert(bootState.lastReaderKeepUnread === true, "Cold-start morrow-message link must keepUnread");
    assert(bootState.linkNoticeCount === 0, "Valid cold-start link emitted unexpected notice");
    await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 1,
      "Cold-start morrow-message Reader did not close", 320);
    const recoveredState = await morrow.invoke("host:updateGetState");
    assert(
      typeof recoveredState?.error === "string" && recoveredState.error.includes("Recovered interrupted update swap"),
      "Startup journal recovery diagnostic missing from host:updateGetState",
    );
    return "Live cold-start URL and journal recovery passed";
  }
  assert(
    bootState.lastLinkNotice === "That local message link is unavailable." && bootState.linkNoticeCount === 1,
    "Invalid cold-start morrow-message link did not emit generic unavailable notice",
  );
  return "Live cold-start invalid URL rejection passed";
}

// 1. Settings read/write + validation (desktop-runtime)
assert(await morrow.invoke("config:getTheme") === "light", "Initial theme mismatch");
assert(await morrow.invoke("morrow:configGetTimeFormat") === "24h", "Initial timeFormat mismatch");
assert(await morrow.invoke("config:setTheme", "dark") === "dark", "setTheme failed");
assert(await morrow.invoke("morrow:configSetAccent", "#112233") === "#112233", "setAccent failed");
assert(await morrow.invoke("morrow:configSetUndoSendDelaySeconds", 15) === 15, "setUndoSendDelaySeconds failed");
assert(await morrow.invoke("morrow:configSetTranslateTargetLanguage", "Japanese") === "ja", "setTranslateTargetLanguage failed");
assert(await rejection("config:setTheme", "neon") === "Theme must be light or dark", "Invalid theme admitted");
assert(await rejection("morrow:configSetUndoSendDelaySeconds", 99) === "Undo send delay must be 0 to 30 seconds", "Invalid undo delay admitted");

// 2. Window state save + placement (desktop-runtime)
const placement = await morrow.invoke("live:smokeWindowAction", {
  action: "saveMainBounds", width: 860, height: 560,
});
assert(
  placement?.bounds?.width === 860 && placement?.bounds?.height === 560,
  `Saved main window bounds did not round-trip: ${JSON.stringify(placement?.bounds)}`,
);

// 3. SQLite/FTS synthetic mailbox list, search, openEmail, readCachedBody, error envelopes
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

// 6. Open Reader window -> triggers inert Receipt PDF generation + preview + cancel + Reader close
const openedReader = await morrow.openReaderWindow({ accountId: "syn-live", messageId: "msg-1" });
assert(openedReader?.ok === true, "Failed to open Reader window");
const savedReaderBounds = await morrow.invoke("live:smokeWindowAction", {
  action: "saveReaderBounds", width: 780, height: 520,
});
assert(savedReaderBounds === true, "Failed to save Reader window bounds");
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 1,
  "Live Reader + Receipt PDF preview did not complete", 320);

// 6b. ClipboardSink { ok: true } contract, AEAD link round-trip, tamper rejection, and OS openURLs activation
const mintedLink = await morrow.invoke("reader:copyLocalMessageLink", {
  accountId: "syn-live",
  messageId: "msg-1",
  bodyEpoch: 0,
});
assert(
  mintedLink?.ok === true && Object.keys(mintedLink).length === 1,
  "Main copyLocalMessageLink must return strictly { ok: true }",
);
const sealedUri = await morrow.invoke("live:smokeWindowAction", { action: "readClipboard" });
assert(
  typeof sealedUri === "string" && sealedUri.startsWith("morrow-message://open/v1/"),
  "Main AEAD local message link missing from smoke clipboard",
);
const linkPrefix = "morrow-message://open/v1/";
const linkToken = [...sealedUri.slice(linkPrefix.length)];
const tamperPos = linkToken.length - 3;
linkToken[tamperPos] = linkToken[tamperPos] === "A" ? "B" : "A";
const tamperedUri = linkPrefix + linkToken.join("");
assert(
  await rejection("reader:open", { link: tamperedUri }) === "That local message link is unavailable.",
  "Main reader:open accepted tampered AEAD local message link",
);
assert(
  await rejection("reader:open", { link: "morrow-message://open/v1/!invalid!" }) === "That local message link is unavailable.",
  "Main reader:open accepted malformed local message link URI",
);
assert(
  await rejection("reader:open", { link: sealedUri, accountId: "syn-live", messageId: "msg-1" }) === "That local message link is unavailable.",
  "Main reader:open accepted mixed link and raw target payload",
);
const reopenedViaLink = await morrow.invoke("reader:open", { link: sealedUri, keepUnread: true });
assert(reopenedViaLink?.ok === true, "Failed to open Reader via valid AEAD local message link");
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 2,
  "Live Reader AEAD link round-trip did not close", 320);

const ignoredOpen = await morrow.invoke("live:smokeWindowAction", {
  action: "simulateOpenUrls",
  urls: ["https://example.invalid/ignored", "mailto:ignored@example.invalid"],
});
assert(ignoredOpen?.readerOpen === false && ignoredOpen?.linkNoticeCount === 0,
  "Non-morrow-message URLs should be ignored silently: " + JSON.stringify(ignoredOpen));

const badOpen = await morrow.invoke("live:smokeWindowAction", {
  action: "simulateOpenUrls",
  urls: [tamperedUri],
});
assert(
  badOpen?.readerOpen === false
    && badOpen?.lastLinkNotice === "That local message link is unavailable."
    && badOpen?.linkNoticeCount === 1,
  "Invalid openURLs did not display generic unavailable notice",
);

const goodOpen = await morrow.invoke("live:smokeWindowAction", {
  action: "simulateOpenUrls",
  urls: ["https://example.invalid/also-ignored", sealedUri],
});
assert(goodOpen?.readerOpen === true && goodOpen?.linkNoticeCount === 1,
  "Valid openURLs did not open native Reader");
await wait(async () => {
  const st = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
  return st?.readersClosed === 3 && st?.lastReaderKeepUnread === true;
}, "openURLs native Reader with keepUnread=true did not complete", 320);

// 6c. In-process secrets-store sandbox & updater-policy + quiescence gate
const secretsSvc = await morrow.invoke("live:smokeWindowAction", { action: "secretsService" });
assert(secretsSvc === "memory", `Expected sandbox MemoryStore service, got ${secretsSvc}`);

const updInitial = await morrow.invoke("host:updateGetState");
assert(updInitial?.platform === "darwin" && updInitial?.enabled === false && updInitial?.requiresExplicitInstall === true,
  "host:updateGetState snapshot mismatch");
const updChecked = await morrow.invoke("host:updateCheck");
assert(typeof updChecked?.lastCheckedAt === "string", "host:updateCheck did not update lastCheckedAt");
const updManual = await morrow.invoke("host:updateManual");
assert(updManual?.manualRequired === true, "host:updateManual did not mark manualRequired");

const prepareEvents = [];
const resumeEvents = [];
const stateEvents = [];
const offPrep = morrow.on("host:updatePrepareForInstall", e => prepareEvents.push(e));
const offResume = morrow.on("host:updateResume", e => resumeEvents.push(e));
const offUpdState = morrow.on("host:updateState", e => stateEvents.push(e));
const updInstall = await morrow.invoke("host:updateInstall");
assert(updInstall?.installing === true, "host:updateInstall did not enter installing preparation");
await wait(
  () => prepareEvents.length >= 1 && resumeEvents.length >= 1 && !document.body.inert,
  "Update quiescence prepare/resume cycle did not settle",
);
assert(stateEvents.some(s => s?.installing === false), "Update state did not settle after resume");
offPrep();
offResume();
offUpdState();
morrow.reportUpdateReady();

// 6d. W2-0 Parity (3 drifted channels), 6 system channels, 15 dedicated methods & 27-channel EventBus
for (const method of [
  "reportUpdateReady", "replyUpdatePreparation", "replyQuitScheduledShown", "replyQuitScheduled",
  "openComposeWindow", "pullComposeSeed", "setComposeTitle", "allowComposeClose",
  "openTranslateWindow", "pullTranslateSeed", "reportTranslate",
  "openReaderWindow", "openEmailForReader", "pullReaderSeed", "arrangeReaderPair",
]) {
  assert(typeof morrow[method] === "function", `Missing dedicated renderer method: ${method}`);
}

const arranged = await morrow.arrangeReaderPair();
assert(arranged?.ok === false, "reader:arrangePair should fail gracefully without two readers");

const templatesRes = await morrow.invoke("mail:listTemplates", { accountId: "syn-live" });
assert(templatesRes?.success === false && templatesRes.error?.code === "mail_not_ready",
  "mail:listTemplates macOS parity check failed");

const zipMissing = await morrow.invoke("mail:previewAttachmentData", {
  accountId: "syn-live", emailId: "msg-1", attachmentId: "missing",
});
assert(zipMissing?.success === false && zipMissing.error?.code === "not-found",
  "mail:previewAttachmentData macOS parity check failed");

const botAccess = await morrow.invoke("bot:getAccess");
assert(botAccess?.success === true && Array.isArray(botAccess.data?.accounts) && botAccess.data.accounts.length === 2 && botAccess.data.bindHost === "127.0.0.1",
  "bot:getAccess macOS parity check failed");

const debugLog = await morrow.invoke("host:getDebugLog", { limit: 50 });
assert(debugLog?.success === true && Array.isArray(debugLog.data?.lines), "host:getDebugLog failed");

const copiedTable = await morrow.invoke("mail-list:copyAsTable", [{
  from: "Alice <alice@example.invalid>",
  subject: "=SUM(1,2) " + "x".repeat(5000),
  received: "2026-07-10T10:00:00Z",
  link: { accountId: "syn-live", messageId: "msg-1", bodyEpoch: 0 },
}]);
assert(copiedTable?.ok === true && copiedTable.count === 1, "mail-list:copyAsTable >4KB failed");
const copiedTableTsv = await morrow.invoke("live:smokeWindowAction", { action: "readClipboard" });
assert(typeof copiedTableTsv === "string" && copiedTableTsv.includes("'=SUM(1,2)") && copiedTableTsv.includes("morrow-message://open/v1/"),
  "mail-list:copyAsTable TSV formula guard or local link missing");

const checklistAdd = await morrow.invoke("reader:privateChecklist", {
  accountId: "syn-live", messageId: "msg-1", bodyEpoch: 0, action: "add", text: "Check invoice total",
});
assert(checklistAdd?.ok === true && checklistAdd.items?.length === 1 && checklistAdd.items[0].text === "Check invoice total",
  "reader:privateChecklist add failed");
const checklistList = await morrow.invoke("reader:privateChecklist", {
  accountId: "syn-live", messageId: "msg-1", bodyEpoch: 0, action: "list",
});
assert(checklistList?.ok === true && checklistList.items?.length === 1, "reader:privateChecklist list failed");

const finalState = await morrow.invoke("live:smokeWindowAction", { action: "receiptState" });
assert(finalState?.pasteboardUnchanged === true, "Smoke run modified host NSPasteboard");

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

return "Live non-credential Rust IPC handlers passed in WKWebView";
