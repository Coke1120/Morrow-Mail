"use strict";

const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { spawnCargo } = require("./fixtures/rust-parity/cargo-run");
const { once } = require("node:events");
const { readFileSync } = require("node:fs");
const path = require("node:path");
const { createInterface } = require("node:readline");
const vm = require("node:vm");
const { bindRustIpc, normalizeRustIpcError } = require("./fixtures/rust-parity/ipc-rust-dispatch");

const root = path.join(__dirname, "..");
const read = file => readFileSync(path.join(root, file), "utf8");

function preload(file) {
  const calls = [];
  let api;
  const context = vm.createContext({ require: () => ({
    contextBridge: { exposeInMainWorld: (_name, value) => { api = value; } },
    ipcRenderer: {
      invoke: (channel, ...args) => calls.push(["invoke", channel, structuredClone(args)]),
      send: (channel, ...args) => calls.push(["send", channel, structuredClone(args)]),
    },
  }) });
  vm.runInContext(read(file), context, { filename: file });
  function call(method, ...args) {
    api[method](...args);
    assert.equal(calls.length, 1, method);
    return calls.pop();
  }
  return { api, context, call };
}

async function check(decide) {
  const renderer = preload("renderer/preload.js");
  const ai = preload("scripts/fixtures/rust-parity/setup-preload.js");
  const pdf = preload("scripts/fixtures/rust-parity/receipt-pdf-preview-preload.js");
  const invokes = Array.from(vm.runInContext("INVOKE", renderer.context));
  const events = Array.from(vm.runInContext("EVENTS", renderer.context));
  assert.equal(invokes.length, 283);
  assert.equal(events.length, 27);
  assert.equal(new Set(invokes).size, 283);
  assert.equal(new Set(events).size, 27);

  const owner = new Map();
  const windowChannels = require("./fixtures/rust-parity/window-channels.json");
  for (const name of ["reader", "compose", "translate"]) {
    for (const channel of windowChannels[name]) owner.set(channel, name);
  }
  for (const method of Object.keys(ai.api)) owner.set(ai.call(method, "sample")[1], "aiSetup");
  for (const method of Object.keys(pdf.api)) owner.set(pdf.call(method)[1], "receiptPdf");
  for (const channel of [
    "reader:copyLocalMessageLink", "reader:privateChecklist", "reader:clearLocalMessageLink",
  ]) owner.set(channel, "reader");
  for (const channel of [
    "host:updateGetState", "host:updateCheck", "host:updateInstall", "host:updateManual",
    "host:updateStartupReady", "host:updatePrepared", "app:quitScheduledShown",
    "app:quitScheduledChoice", "mail-list:copyAsTable",
  ]) owner.set(channel, "main");

  const handlers = Object.fromEntries([...new Set(["bus", ...owner.values()])].map(name => [
    name, Object.fromEntries(["invoke", "send"].map(operation => [
      operation, (event, channel, ...args) => ({ name, operation, event, channel, args }),
    ])),
  ]));
  function bind(window, options = {}) {
    const event = { sender: {}, senderFrame: {} };
    return { event, ipc: bindRustIpc({
      window, ownsEvent: input => input?.sender === event.sender && input.senderFrame === event.senderFrame,
      isCurrent: () => true, decide, handlers, ...options,
    }) };
  }
  async function roundTrip({ ipc, event }, [operation, channel, args]) {
    assert.deepEqual(await ipc[operation](event, channel, ...args),
      { name: owner.get(channel) || "bus", operation, event, channel, args }, channel);
  }

  const methodArgs = { nonce: "test", ok: true, choice: "stay" };
  const windows = ["main", "reader", "compose", "translate"];
  const peers = windows.map(window => ({ window, ...bind(window) }));
  const translateAllowedInvokes = new Set([
    "translate:pullSeed",
    "config:getTheme",
    "morrow:configGetAccent",
    "morrow:configGetTranslateTargetLanguage",
    "mail:translateStart",
    "mail:translateCancel",
  ]);
  const translateAllowedEvents = new Set([
    "translate:update",
    "mail:translate:event",
  ]);
  const readerAllowedEvents = new Set([
    "mail:translate:event",
    "mail:bodyUpdated",
    "mail:emailsUpdated",
    "mail:actionsSettled",
    "mail:accountsUpdated",
    "mail:localFoldersUpdated",
    "mail:attachmentProgress",
    "timeline:progress",
  ]);
  const composeAllowedEvents = new Set([
    "compose:requestClose",
    "aiDraftWrite:event",
    "mail:accountsUpdated",
    "mail:attachmentProgress",
  ]);
  const readerAllowedBusInvokes = new Set([
    "mail:listAccounts",
    "config:getTheme",
    "morrow:configGetAccent",
    "morrow:configGetAutoLoadRemoteImages",
    "morrow:configGetTranslateTargetLanguage",
    "morrow:configGetTimeFormat",
    "morrow:configGetDateFormat",
    "morrow:configGetConversationViewEnabled",
    "morrow:configGetSnoozeEffective",
    "mail:openEmail",
    "mail:readCachedBody",
    "mail:previewAttachmentData",
    "mail:prepareSummary",
    "mail:summarizeEmail",
    "mail:cancelSummary",
    "mail:translateStart",
    "mail:translateCancel",
    "mail:markRead",
    "mail:markReadBatch",
    "mail:toggleStar",
    "mail:toggleStarBatch",
    "mail:archive",
    "mail:delete",
    "mail:moveToFolder",
    "mail:snoozeThread",
    "mail:unsnoozeThread",
    "mail:listProviderFolders",
    "mail:modifyMessageLabels",
    "mail:moveProviderMessage",
    "mail:unsubscribe",
    "mail:grantRules",
    "mail:listInboxRules",
    "mail:saveInboxRule",
    "mail:deleteInboxRule",
    "mail:localFolders",
    "mail:moveLocalMessage",
    "mail:exportLocalMessage",
    "mail:listSnoozed",
    "mail:downloadAttachment",
    "mail:revealSavedAttachment",
    "mail:downloadAttachmentsZip",
    "mail:attachmentSaveList",
    "mail:fetchAttachmentBytes",
    "mail:previewAttachedMessage",
    "mail:cancelAttachmentRequest",
    "mail:openAttachmentExternally",
    "mail:prepareForward",
    "mail:reviewForwardOriginals",
    "mail:stageForwardOriginals",
    "mail:prepareDraft",
    "mail:readDraftWording",
    "mail:getComposeContext",
    "mail:dsnRedraft",
    "mail:sentFollowups",
    "aiDraftWrite:replySuggestions",
    "timeline:check",
    "timeline:search",
    "timeline:source",
    "timeline:prepare",
    "timeline:generate",
    "timeline:cancel",
    "timeline:list",
    "timeline:get",
    "timeline:export",
  ]);
  const composeAllowedBusInvokes = new Set([
    "mail:listAccounts",
    "config:getTheme",
    "morrow:configGetAccent",
    "morrow:configGetAiWriteAutoOpenOnReply",
    "morrow:configGetAutoLoadRemoteImages",
    "morrow:configGetMarkReadCompletesAgentTodos",
    "morrow:configGetTranslateTargetLanguage",
    "morrow:configGetUndoSendDelaySeconds",
    "morrow:configGetComposeQuoteWidth",
    "morrow:configGetDefaultScheduleDelayMinutes",
    "morrow:configGetTimeFormat",
    "morrow:configGetDateFormat",
    "mail:send",
    "mail:getComposeContext",
    "mail:prepareDraft",
    "mail:prepareForward",
    "mail:reviewForwardOriginals",
    "mail:stageForwardOriginals",
    "mail:dsnRedraft",
    "mail:upsertDraft",
    "mail:readDraftWording",
    "mail:scheduleSend",
    "mail:listScheduled",
    "mail:cancelScheduled",
    "mail:restoreScheduled",
    "mail:editScheduled",
    "mail:listTemplates",
    "mail:listSignatures",
    "mail:upsertSignature",
    "mail:deleteSignature",
    "mail:suggestRecipients",
    "mail:listFromCache",
    "mail:listThreadMessages",
    "mail:readCachedBody",
    "mail:openEmail",
    "mail:previewAttachmentData",
    "emailBrain:getComposeSettings",
    "aiDraftWrite:start",
    "aiDraftWrite:cancel",
    "aiDraftWrite:replySuggestions",
    "calendar:list",
    "nativeAgent:home:replyTarget",
    "nativeAgent:home:todoUpdate",
    "mail:uploadAttachment",
    "mail:downloadAttachment",
    "mail:revealSavedAttachment",
    "mail:downloadAttachmentsZip",
    "mail:attachmentSaveList",
    "mail:fetchAttachmentBytes",
    "mail:previewAttachedMessage",
    "mail:cancelAttachmentRequest",
    "mail:openAttachmentExternally",
  ]);
  const mainBlockedInvokes = new Set([
    "reader:pullSeed",
  ]);
  const stringPayloadInvokes = new Set([
    "compose:setTitle",
    "host:chatgptCallback",
    "host:chatgptSelect",
  ]);
  const objectPayloadInvokes = new Set([
    "host:aiSaveConfig",
    "host:aiConsentGrant",
    "host:chatgptPreferences",
  ]);
  function isWindowAllowed(window, operation, channel) {
    if (operation === "subscribe") {
      if (window === "translate") return translateAllowedEvents.has(channel);
      if (window === "reader") return readerAllowedEvents.has(channel);
      if (window === "compose") return composeAllowedEvents.has(channel);
      return window === "main";
    }
    if (operation === "send") {
      if (channel === "compose:allowClose") return window === "compose";
      return window === "main";
    }
    const chOwner = owner.get(channel) || "bus";
    if (window === "translate") return translateAllowedInvokes.has(channel);
    if (window === "main") return !mainBlockedInvokes.has(channel);
    if (window === "reader") {
      return (
        chOwner === "reader"
        || (chOwner === "bus" && readerAllowedBusInvokes.has(channel))
        || chOwner === "translate"
        || channel === "compose:open"
        || channel === "compose:pullSeed"
        || channel === "compose:setTitle"
      );
    }
    if (window === "compose") {
      return (
        chOwner === "compose"
        || (chOwner === "bus" && composeAllowedBusInvokes.has(channel))
        || channel === "reader:open"
        || channel === "translate:pullSeed"
      );
    }
    return false;
  }
  function sampleInvokeArg(channel) {
    if (stringPayloadInvokes.has(channel)) return "fixture";
    if (objectPayloadInvokes.has(channel)) return {};
    return undefined;
  }

  const admittedInvokes = new Set();
  const admittedDedicated = new Set();
  for (const peer of peers) {
    for (const channel of invokes) {
      const call = renderer.call("invoke", channel, sampleInvokeArg(channel));
      if (isWindowAllowed(peer.window, "invoke", channel)) {
        await roundTrip(peer, call);
        admittedInvokes.add(channel);
      } else {
        await assert.rejects(
          peer.ipc.invoke(peer.event, channel, ...call[2]),
          { message: "Unsupported channel" },
          `${peer.window} must reject invoke ${channel}`,
        );
      }
    }
    const dedicated = Object.keys(renderer.api).filter(name => name !== "invoke" && name !== "on");
    assert.equal(dedicated.length, 15);
    for (const method of dedicated) {
      const call = renderer.call(method, methodArgs);
      if (isWindowAllowed(peer.window, call[0], call[1])) {
        await roundTrip(peer, call);
        admittedDedicated.add(method);
      } else {
        await assert.rejects(
          peer.ipc[call[0]](peer.event, call[1], ...call[2]),
          { message: "Unsupported channel" },
          `${peer.window} must reject dedicated ${method} (${call[1]})`,
        );
      }
    }
    for (const channel of events) {
      const deliveries = [];
      if (isWindowAllowed(peer.window, "subscribe", channel)) {
        const first = peer.ipc.subscribe(peer.event, channel, data => deliveries.push(data));
        const second = peer.ipc.subscribe(peer.event, channel, data => deliveries.push(data));
        for (const other of peers.filter(other => other !== peer)) await other.ipc.publish(channel, "other window");
        first();
        const data = { event: channel };
        await peer.ipc.publish(channel, data);
        assert.deepEqual(deliveries, [data], `${peer.window} ${channel}`);
        second();
        await peer.ipc.publish(channel, "after removal");
        assert.deepEqual(deliveries, [data], `${peer.window} ${channel}`);
      } else {
        assert.equal(
          (await decide({ request: "route", window: peer.window, operation: "subscribe", channel, payload: "none" })).rejection,
          "unsupportedChannel",
          `${peer.window} must reject route subscribe ${channel}`,
        );
        const blocked = peer.ipc.subscribe(peer.event, channel, data => deliveries.push(data));
        await peer.ipc.publish(channel, { event: channel });
        assert.deepEqual(deliveries, [], `${peer.window} must not receive blocked event ${channel}`);
        blocked();
      }
    }
  }
  assert.equal(admittedInvokes.size, invokes.length);
  assert.equal(admittedDedicated.size, 15);

  const setup = bind("aiSetup");
  const receipt = bind("receiptPdf");
  assert.equal(Object.keys(ai.api).length, 15);
  assert.equal(Object.keys(pdf.api).length, 4);
  for (const method of Object.keys(ai.api)) {
    const arg = ["chatgptCallback", "chatgptSelect", "chatgptSignOut"].includes(method) ? "fixture" : {};
    await roundTrip(setup, ai.call(method, arg));
  }
  for (const method of Object.keys(pdf.api)) await roundTrip(receipt, pdf.call(method));

  const { ipc, event } = peers[0];
  for (const channel of ["mail:unknown", "mail:bodyUpdated", "receipt-pdf:save", "host:updatePrepared"]) {
    await assert.rejects(ipc.invoke(event, channel), { message: "Unsupported channel" });
  }
  for (const peer of [setup, receipt]) {
    await assert.rejects(peer.ipc.invoke(peer.event, "mail:send"), { message: "Unsupported channel" });
    peer.ipc.subscribe(peer.event, "mail:bodyUpdated", () => assert.fail("helper event leaked"));
    await peer.ipc.publish("mail:bodyUpdated", {});
  }
  ipc.subscribe(event, "mail:unknown", () => assert.fail("unknown event was delivered"));
  await ipc.publish("mail:unknown", {});
  await assert.rejects(ipc.invoke({ ...event, senderFrame: {} }, "mail:send"), { message: "Unsupported channel" });
  await assert.rejects(ipc.invoke(event, "compose:setTitle", {}), { message: "Invalid payload" });
  await assert.rejects(peers[3].ipc.invoke(peers[3].event, "compose:setTitle", "bad"), { message: "Unsupported channel" });
  await assert.rejects(peers[2].ipc.invoke(peers[2].event, "compose:setTitle", {}), { message: "Invalid payload" });
  for (const ch of ["host:aiSaveConfig", "host:aiConsentGrant", "host:chatgptPreferences"]) {
    await assert.rejects(ipc.invoke(event, ch), { message: "Invalid payload" }, `main ${ch} rejects empty`);
    await assert.rejects(ipc.invoke(event, ch, "bad"), { message: "Invalid payload" }, `main ${ch} rejects string`);
  }
  for (const ch of ["host:chatgptCallback", "host:chatgptSelect"]) {
    await assert.rejects(ipc.invoke(event, ch, {}), { message: "Invalid payload" }, `main ${ch} rejects object`);
  }
  await assert.rejects(ipc.invoke(event, "mail:send", {}, {}), { message: "Invalid payload" });
  await assert.rejects(ipc.send(event, "app:quitScheduledChoice", { nonce: "n", choice: "bad" }), { message: "Invalid payload" });
  await assert.rejects(receipt.ipc.invoke(receipt.event, "receipt-pdf:bytes", {}), { message: "Invalid payload" });

  const closing = bind("reader");
  closing.ipc.subscribe(closing.event, "reader:openFailed", () => assert.fail("closed window received event"));
  const pending = closing.ipc.invoke(closing.event, "mail:openEmail", {});
  closing.ipc.dispose();
  await assert.rejects(pending, { message: "Unsupported channel" });
  await closing.ipc.publish("reader:openFailed", {});

  // Exercise the dispatch bridge against an isolated synthetic bus endpoint.
  const error = { code: "temporary", message: "Try again", status: 429, retryable: true };
  const failure = { success: false, error };
  const richFailure = { success: false, error: { ...error, retryAfterMs: 1000 }, receipt: "fixture" };
  const transportError = new Error("Host rejected the operation");
  const bus = {
    handle(_event, channel) {
      if (channel === "mail:listFromCache") return failure;
      if (channel === "mail:listFromNetwork") return Promise.resolve(richFailure);
      if (channel === "mail:send") throw transportError;
      return undefined;
    },
  };
  const bridge = bind("main", { handlers: { bus: { invoke: bus.handle } } });
  for (const channel of ["mail:listFromCache", "mail:listFromNetwork", "config:getTheme"]) {
    assert.equal(await bridge.ipc.invoke(bridge.event, channel), await bus.handle(bridge.event, channel));
  }
  assert.deepEqual(await normalizeRustIpcError(decide, error), failure);
  assert.deepEqual(await normalizeRustIpcError(decide, "Unreachable"), { success: false, error: {
    code: "ipc-error", message: "Unreachable", status: 0, retryable: false,
  } });
  for (const [input, message] of [[undefined, "Request failed"], [new Error("Try again"), "Try again"]]) {
    assert.deepEqual(await normalizeRustIpcError(decide, input), { success: false, error: {
      code: "ipc-error", message, status: 0, retryable: false,
    } });
  }
  const publicError = Object.assign(new Error(error.message, { cause: new Error("Private cause") }), error);
  assert.deepEqual(await normalizeRustIpcError(request => {
    assert.deepEqual(request.error, error, "only public fields cross the JSONL boundary");
    return decide(request);
  }, publicError), failure);
  await assert.rejects(bridge.ipc.invoke(bridge.event, "mail:send"), value => value === transportError);
  const bytes = Buffer.from("%PDF-fixture");
  const preview = bind("receiptPdf", { handlers: { receiptPdf: { invoke: () => bytes } } });
  assert.equal(await preview.ipc.invoke(preview.event, "receipt-pdf:bytes"), bytes);

  // Exercise Rust EventBus (27 subscriptions, Translate whitelist, disposer, navigation cleanup, broadcast queue).
  const mainDoc = (await decide({ request: "bindDocument", window: "main" })).documentId;
  const readerDoc = (await decide({ request: "bindDocument", window: "reader" })).documentId;
  const composeDoc = (await decide({ request: "bindDocument", window: "compose" })).documentId;
  const translateDoc = (await decide({ request: "bindDocument", window: "translate" })).documentId;
  const setupDoc = (await decide({ request: "bindDocument", window: "aiSetup" })).documentId;
  assert.equal((await decide({ request: "subscribe", documentId: setupDoc, channel: "mail:bodyUpdated" })).rejection, "unsupportedChannel");
  assert.equal((await decide({ request: "subscribe", documentId: mainDoc, channel: "mail:unknown" })).rejection, "unsupportedChannel");

  for (const channel of events) {
    const sub = await decide({ request: "subscribe", documentId: translateDoc, channel });
    if (translateAllowedEvents.has(channel)) {
      assert.ok(Number.isInteger(sub.subscriptionId), `translate must allow EventBus subscribe ${channel}`);
    } else {
      assert.equal(sub.rejection, "unsupportedChannel", `translate must reject EventBus subscribe ${channel}`);
    }
  }
  assert.ok(Number.isInteger((await decide({ request: "subscribe", documentId: composeDoc, channel: "aiDraftWrite:event" })).subscriptionId));
  assert.equal((await decide({ request: "disposeDocument", documentId: translateDoc })).disposed, true);
  assert.equal((await decide({ request: "disposeDocument", documentId: composeDoc })).disposed, true);

  const subs = [];
  for (const channel of events) {
    const sub = await decide({ request: "subscribe", documentId: mainDoc, channel });
    assert.ok(Number.isInteger(sub.subscriptionId), channel);
    subs.push([channel, sub.subscriptionId]);
  }
  const readerSub = (await decide({ request: "subscribe", documentId: readerDoc, channel: "mail:bodyUpdated" })).subscriptionId;
  assert.equal((await decide({ request: "unsubscribe", documentId: mainDoc, subscriptionId: subs[0][1] })).unsubscribed, true);
  assert.equal((await decide({ request: "publish", channel: "mail:bodyUpdated", data: { id: "m1" } })).queued, 2);
  const mainEvents = (await decide({ request: "drain", documentId: mainDoc })).events;
  const readerEvents = (await decide({ request: "drain", documentId: readerDoc })).events;
  assert.equal(mainEvents.length, 1);
  assert.equal(mainEvents[0].channel, "mail:bodyUpdated");
  assert.equal(readerEvents.length, 1);
  assert.equal(readerEvents[0].subscriptionId, readerSub);

  assert.deepEqual(await decide({ request: "navigateDocument", documentId: mainDoc }), { navigated: true, generation: 1 });
  assert.equal((await decide({ request: "publish", documentId: mainDoc, channel: "host:updateState", data: { state: "idle" } })).queued, 0);
  assert.equal((await decide({ request: "disposeDocument", documentId: readerDoc })).disposed, true);
  assert.equal((await decide({ request: "subscribe", documentId: readerDoc, channel: "reader:openFailed" })).rejection, "unsupportedChannel");

  // Exercise Rust dedicated method summary, payload contracts & domain router convergence.
  const summary = await decide({ request: "inspectDedicated" });
  assert.equal(summary.renderer.length, 15);
  assert.equal(summary.aiSetupCount, 15);
  assert.equal(summary.receiptPdfCount, 4);
  const dedicatedNames = Object.keys(renderer.api).filter(name => name !== "invoke" && name !== "on");
  assert.deepEqual(summary.renderer.map(entry => entry.method), dedicatedNames);
  for (const entry of summary.renderer) {
    assert.equal(entry.owner, owner.get(entry.channel) || "bus", `dedicated owner for ${entry.method} (${entry.channel})`);
  }

  assert.deepEqual(
    await decide({ request: "inspectDedicated", window: "main", operation: "send", channel: "app:quitScheduledShown", arg: { nonce: "q1" } }),
    { owner: "main", detail: { nonce: "q1" } },
  );
  assert.deepEqual(
    await decide({ request: "inspectDedicated", window: "main", operation: "send", channel: "app:quitScheduledChoice", arg: { nonce: "q1", choice: "view" } }),
    { owner: "main", detail: { nonce: "q1", choice: "view" } },
  );
  assert.equal(
    (await decide({ request: "inspectDedicated", window: "main", operation: "send", channel: "app:quitScheduledChoice", arg: { nonce: "", choice: "quit" } })).rejection,
    "invalidPayload",
  );
  assert.deepEqual(
    await decide({ request: "inspectDedicated", window: "compose", operation: "send", channel: "compose:allowClose", argc: 0 }),
    { owner: "compose", detail: null },
  );
  assert.deepEqual(
    await decide({ request: "inspectDedicated", window: "reader", operation: "invoke", channel: "reader:arrangePair", argc: 0 }),
    { owner: "reader", detail: null },
  );
  assert.deepEqual(
    await decide({ request: "inspectDedicated", window: "main", operation: "invoke", channel: "translate:report", arg: { reqId: "tr1", type: "done" } }),
    { owner: "translate", detail: null },
  );
  assert.deepEqual(
    await decide({ request: "inspectDedicated", window: "reader", operation: "invoke", channel: "translate:report", arg: { reqId: "tr1", type: "done" } }),
    { owner: "translate", detail: null },
  );
  assert.equal(
    (await decide({ request: "inspectDedicated", window: "translate", operation: "invoke", channel: "translate:report", arg: { reqId: "tr1", type: "done" } })).rejection,
    "unsupportedChannel",
  );
  assert.equal(
    (await decide({ request: "inspectDedicated", window: "compose", operation: "invoke", channel: "translate:report", arg: { reqId: "tr1", type: "done" } })).rejection,
    "unsupportedChannel",
  );
  assert.deepEqual(
    await decide({ request: "inspectDedicated", window: "main", operation: "invoke", channel: "mail-list:copyAsTable", arg: [] }),
    { owner: "main", detail: null },
  );
  assert.deepEqual(
    await decide({ request: "inspectDedicated", window: "reader", operation: "invoke", channel: "reader:privateChecklist", arg: { action: "list" } }),
    { owner: "reader", detail: null },
  );

  const tplOk = await decide({ request: "inspectDomain", channel: "mail:listTemplates", payload: { accountId: "acc-1" } });
  assert.equal(tplOk.admitted, true);
  assert.equal(tplOk.contract.ok, true);
  const tplErr = await decide({ request: "inspectDomain", channel: "mail:listTemplates", payload: {} });
  assert.equal(tplErr.contract.success, false);
  assert.equal(tplErr.contract.error.code, "template_mailbox");

  const attOk = await decide({
    request: "inspectDomain", channel: "mail:previewAttachmentData",
    payload: { accountId: "acc-1", emailId: "m-1", attachmentId: "att-1" },
    seed: { accountId: "acc-1", messageId: "m-1" },
  });
  assert.equal(attOk.admitted, true);
  assert.equal(attOk.contract.ok, true);
  const attBad = await decide({
    request: "inspectDomain", channel: "mail:previewAttachmentData",
    payload: { accountId: "acc-1", emailId: "m-1", attachmentId: "att-1", extra: true },
  });
  assert.equal(attBad.contract.error.code, "invalid");

  const bot = await decide({
    request: "inspectDomain", channel: "bot:getAccess",
    payload: { accounts: [{ accountId: "syn-1", email: "syn@example.invalid", displayName: "Syn" }] },
  });
  assert.equal(bot.admitted, true);
  assert.equal(bot.contract.snapshot.bindHost, "127.0.0.1");
  assert.equal(bot.contract.snapshot.port, 47831);
  assert.equal(bot.contract.snapshot.accounts[0].accountId, "syn-1");

  for (const closed of ["mail:connectImapSmtp", "mail:oauthStatus", "mail:send", "mail:delete", "host:aiTest", "bot:mintGrant"]) {
    assert.equal((await decide({ request: "inspectDomain", channel: closed })).admitted, false, closed);
  }
  for (const largeCh of [
    "nativeAgent:chat",
    "nativeAgent:memorySet",
    "emailBrain:addWritingRule",
    "emailBrain:setWritingRule",
    "emailBrain:addCategoryViaPrompt",
    "mail:markReadBatch",
    "mail:toggleStarBatch",
    "mail:archiveBatch",
    "mail:deleteBatch",
    "mail:moveLocalMessage",
    "mail:moveToFolder",
    "mail:reviewForwardOriginals",
    "mail:stageForwardOriginals",
    "mail:undoRemoval",
    "mail:restoreScheduled",
    "mail:importGoogleOauth",
    "host:getDebugLog",
    "emailBrain:saveComposeSettings",
    "morrow:configSetSidebarCollapsedFolders",
    "timeline:prepare",
    "reader:privateChecklist",
    "mail:attachmentSaveList",
    "mail:downloadAttachment",
    "mail:fetchAttachmentBytes",
    "mail:previewAttachmentData",
    "mail:openAttachmentExternally",
    "mail:uploadAttachment",
  ]) {
    const cap = await decide({ request: "inspectMaxPayload", channel: largeCh });
    assert.equal(cap.maxBytes, 38_000_000, largeCh);
  }
  for (const mediumCh of [
    "calendar:list",
    "emailBrain:fixCategory",
    "emailBrain:fixItem",
    "mail:listFromCache",
  ]) {
    const cap = await decide({ request: "inspectMaxPayload", channel: mediumCh });
    assert.equal(cap.maxBytes, 262_144, mediumCh);
  }
  for (const cappedCh of [
    "nativeAgent:sendChat",
    "nativeAgent:saveMemory",
    "emailBrain:saveRules",
    "receipt-pdf:prepare",
    "mail:listAccounts",
    "receipt-pdf:save",
  ]) {
    const cap = await decide({ request: "inspectMaxPayload", channel: cappedCh });
    assert.equal(cap.maxBytes, 4096, cappedCh);
  }
  console.log("Rust dispatcher matches 283 invokes, 27 events and 15/15/4 dedicated methods across six window roles.");
}

function checkPhase1RuntimeSeamSources() {
  const norm = file => read(file).replace(/\r\n/g, "\n");
  const libSrc = norm("rust/ipc-dispatcher/src/lib.rs");
  assert.match(libSrc, /^#!\[forbid\(unsafe_code\)\]/m, "ipc-dispatcher must forbid unsafe_code");
  assert.match(libSrc, /^pub mod cancel;/m, "ipc-dispatcher must export cancel module");
  assert.match(libSrc, /^pub mod runtime_seam;/m, "ipc-dispatcher must export runtime_seam module");

  const cancelSrc = norm("rust/ipc-dispatcher/src/cancel.rs");
  for (const sym of ["pub struct CancelToken", "pub struct CancelTree", "pub enum CancelSurface", "pub fn cancel_surface_before_epoch"]) {
    assert.ok(cancelSrc.includes(sym), `cancel.rs missing ${sym}`);
  }

  const seamSrc = norm("rust/ipc-dispatcher/src/runtime_seam.rs");
  for (const sym of ["pub enum QoSLane", "pub enum HttpProfile", "pub enum DomainMutation", "pub struct RuntimeHandle", "pub struct StorageHandle", "pub struct HttpClientHandle"]) {
    assert.ok(seamSrc.includes(sym), `runtime_seam.rs missing ${sym}`);
  }

  const spokeSrc = norm("rust/ipc-dispatcher/src/spoke.rs");
  for (const method of [
    "fn request_cancel_token(&self) -> Option<CancelToken>",
    "fn qos_lane(&self) -> Option<QoSLane>",
    "fn runtime_handle(&self) -> Option<RuntimeHandle>",
    "fn storage_handle(&self) -> Option<StorageHandle>",
    "fn http_client_handle(&self, _profile: HttpProfile) -> Option<HttpClientHandle>",
    "fn domain_mutation_sink(&self) -> Option<DomainMutationSink>",
  ]) {
    assert.ok(spokeSrc.includes(method), `spoke.rs missing default seam method: ${method}`);
  }
}

async function main() {
  checkPhase1RuntimeSeamSources();
  const child = spawn("cargo", [
    "run", "--quiet", "--locked", "--manifest-path", "rust/ipc-dispatcher/Cargo.toml",
  ], { cwd: root, stdio: ["pipe", "pipe", "inherit"] });
  const exited = once(child, "close");
  const output = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  try {
    await check(async request => {
      child.stdin.write(JSON.stringify(request) + "\n");
      const { value, done } = await output.next();
      assert.ok(!done, "Rust dispatcher closed before replying");
      return JSON.parse(value);
    });
  } finally {
    child.stdin.end();
    assert.deepEqual(await exited, [0, null], "Rust dispatcher exit");
  }
  const testRes = spawnCargo([
    "test", "--locked", "--manifest-path", "rust/ipc-dispatcher/Cargo.toml",
  ], { cwd: root, stdio: "inherit" });
  assert.ifError(testRes.error);
  assert.equal(testRes.status, 0);
}

main().catch(error => { console.error(error); process.exitCode = 1; });
