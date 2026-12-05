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
    goodLink?.ok === true
      && typeof goodLink.link === "string"
      && goodLink.link.startsWith("morrow-message://open/v1/")
      && goodLink.target?.accountId === "syn-live"
      && goodLink.target?.messageId === "msg-1",
    "Reader failed host-derived local link AEAD sealing/validation",
  );
  assert(
    await rejection("reader:copyLocalMessageLink", {
      accountId: "syn-live",
      messageId: "msg-1",
      link: goodLink.link,
    }) === "Unknown message",
    "Reader allowed link parameter on copyLocalMessageLink",
  );
  assert(
    await rejection("reader:open", { link: goodLink.link }) === "Unsupported channel",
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
  action: "saveMainBounds", width: 1040, height: 710,
});
assert(placement?.bounds?.width === 1040 && placement?.bounds?.height === 710, "Saved main window bounds did not round-trip");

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
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 1,
  "Live Reader + Receipt PDF preview did not complete", 320);

// 6b. AEAD local message link round-trip, tamper rejection, and reopening Reader via valid sealed URI
const mintedLink = await morrow.invoke("reader:copyLocalMessageLink", {
  accountId: "syn-live",
  messageId: "msg-1",
  bodyEpoch: 0,
});
assert(
  mintedLink?.ok === true
    && typeof mintedLink.link === "string"
    && mintedLink.link.startsWith("morrow-message://open/v1/")
    && mintedLink.target?.accountId === "syn-live"
    && mintedLink.target?.messageId === "msg-1",
  "Main AEAD local message link mint failed",
);
const linkPrefix = "morrow-message://open/v1/";
const linkToken = [...mintedLink.link.slice(linkPrefix.length)];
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
  await rejection("reader:open", { link: mintedLink.link, accountId: "syn-live", messageId: "msg-1" }) === "That local message link is unavailable.",
  "Main reader:open accepted mixed link and raw target payload",
);
const reopenedViaLink = await morrow.invoke("reader:open", { link: mintedLink.link, keepUnread: true });
assert(reopenedViaLink?.ok === true, "Failed to open Reader via valid AEAD local message link");
await wait(async () => (await morrow.invoke("live:smokeWindowAction", { action: "receiptState" }))?.readersClosed === 2,
  "Live Reader AEAD link round-trip did not close", 320);

// 7. Sensitive / credential boundaries remain unwired
for (const [channel, payload] of [
  ["mail:connectImapSmtp", {}],
  ["mail:addAccount", {}],
  ["mail:listFromNetwork", { accountId: "syn-live", folderId: "INBOX" }],
  ["mail:send", {}],
  ["host:aiTest", {}],
  ["mail:oauthStatus", {}],
]) {
  assert(await rejection(channel, payload) === "Unsupported channel", `Credential/network boundary leaked: ${channel}`);
}

return "Live non-credential Rust IPC handlers passed in WKWebView";
