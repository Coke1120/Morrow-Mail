const mainEntry = "https://morrow.localhost/renderer/index.html";
const readerEntry = mainEntry + "?role=reader";
const translateEntry = mainEntry + "?role=translate";
const composeEntry = mainEntry + "?role=compose";
const aiSetupEntry = "https://morrow.localhost/renderer/ai-setup.html";
const receiptEntry = "https://morrow.localhost/renderer/receipt-pdf-preview.html";
const isReceipt = location.href === receiptEntry;
const isAiSetup = location.href === aiSetupEntry;

const EVENT_CHANNELS = [
  "timeline:progress",
  "host:updatePrepareForInstall",
  "host:updateResume",
  "host:updateState",
  "mail:accountsUpdated",
  "mail:localFoldersUpdated",
  "mail:folderManagementChanged",
  "mail:emailsUpdated",
  "mail:notificationClicked",
  "mail:bodyUpdated",
  "mail:attachmentProgress",
  "mail:actionsSettled",
  "mail:syncStatus",
  "mail:bodySyncStatus",
  "mail:translate:event",
  "translate:update",
  "aiDraftWrite:event",
  "emailBrain:updated",
  "emailBrain:refreshState",
  "emailBrain:rebuildState",
  "emailBrain:scheduleFired",
  "nativeAgent:homeUpdated",
  "host:menuAction",
  "app:confirmQuitScheduled",
  "app:dismissQuitScheduled",
  "compose:requestClose",
  "reader:openFailed",
];
const EVENT_SET = new Set(EVENT_CHANNELS);
const DEFAULT_MAX_PAYLOAD_BYTES = 4096;
const LARGE_MAX_PAYLOAD_BYTES = 38_000_000;
const LARGE_PAYLOAD_CHANNELS = new Set([
  "compose:open",
  "compose:setTitle",
  "compose:translateSelection",
  "translate:open",
  "translate:report",
  "mail:translateStart",
  "mail:prepareSummary",
  "mail:summarizeEmail",
  "mail:prepareDraft",
  "mail:prepareForward",
  "mail:dsnRedraft",
  "mail:upsertDraft",
  "mail:saveTemplate",
  "mail:upsertSignature",
  "mail:scheduleSend",
  "mail:editScheduled",
  "mail:send",
  "mail:uploadAttachment",
  "mail:previewAttachedMessage",
  "mail:downloadAttachment",
  "mail:downloadAttachmentsZip",
  "mail:attachmentSaveList",
  "mail:fetchAttachmentBytes",
  "mail:previewAttachmentData",
  "mail:openAttachmentExternally",
  "mail:transferToLocal",
  "mail:moveLocalMessage",
  "mail:exportLocalMessage",
  "mail:exportLocalMbox",
  "mail:reviewForwardOriginals",
  "mail:stageForwardOriginals",
  "mail:saveInboxRule",
  "mail:vacationPut",
  "mail-list:copyAsTable",
  "mail:markReadBatch",
  "mail:toggleStarBatch",
  "mail:archiveBatch",
  "mail:deleteBatch",
  "mail:moveToFolder",
  "mail:undoRemoval",
  "mail:restoreScheduled",
  "mail:importGoogleOauth",
  "host:getDebugLog",
  "aiDraftWrite:start",
  "aiDraftWrite:replySuggestions",
  "host:aiSaveConfig",
  "host:aiTest",
  "emailBrain:saveComposeSettings",
  "emailBrain:saveCustomSkill",
  "emailBrain:addWritingRule",
  "emailBrain:setWritingRule",
  "emailBrain:saveCategories",
  "emailBrain:addCategoryViaPrompt",
  "emailBrain:runSkill",
  "morrow:configSetSidebarCollapsedFolders",
  "nativeAgent:chat",
  "nativeAgent:memorySet",
  "nativeAgent:triage",
  "timeline:prepare",
  "timeline:generate",
  "timeline:export",
  "calendar:createEvent",
  "calendar:updateEvent",
  "bot:draftComposeSeed",
  "bot:setupText",
  "reader:privateChecklist",
]);

if (window === window.top && [mainEntry, readerEntry, composeEntry, translateEntry, receiptEntry, aiSetupEntry].includes(location.href)) {
  const pending = new Map();
  let nextId = 0;

  const B64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const B64_CHUNK_BYTES = 12288;

  function bytesToBase64(bytes) {
    if (!bytes.length) return "";
    if (typeof btoa === "function") {
      const chunks = [];
      for (let i = 0; i < bytes.length; i += B64_CHUNK_BYTES) {
        chunks.push(btoa(String.fromCharCode.apply(null, bytes.subarray(i, i + B64_CHUNK_BYTES))));
      }
      return chunks.join("");
    }
    const chunks = [];
    for (let i = 0; i < bytes.length; i += B64_CHUNK_BYTES) {
      const end = Math.min(i + B64_CHUNK_BYTES, bytes.length);
      const out = [];
      for (let j = i; j < end; j += 3) {
        const a = bytes[j];
        const hasB = j + 1 < end;
        const hasC = j + 2 < end;
        const b = hasB ? bytes[j + 1] : 0;
        const c = hasC ? bytes[j + 2] : 0;
        const n = (a << 16) | (b << 8) | c;
        out.push(
          B64_ALPHABET[(n >> 18) & 63],
          B64_ALPHABET[(n >> 12) & 63],
          hasB ? B64_ALPHABET[(n >> 6) & 63] : "=",
          hasC ? B64_ALPHABET[n & 63] : "=",
        );
      }
      chunks.push(out.join(""));
    }
    return chunks.join("");
  }

  function toUint8Slice(value) {
    if (ArrayBuffer.isView(value)) {
      return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
    }
    const tag = Object.prototype.toString.call(value);
    if (tag === "[object ArrayBuffer]" || tag === "[object SharedArrayBuffer]") {
      return new Uint8Array(value);
    }
    return null;
  }

  function encodeBridgeValue(value, ancestors) {
    if (value === null || typeof value !== "object") return value;
    const binary = toUint8Slice(value);
    if (binary) return bytesToBase64(binary);
    if (ancestors && ancestors.has(value)) return value;
    if (Array.isArray(value)) {
      const nextAncestors = ancestors || new Set();
      nextAncestors.add(value);
      let changed = false;
      const copy = new Array(value.length);
      for (let i = 0; i < value.length; i += 1) {
        const item = value[i];
        const encoded = encodeBridgeValue(item, nextAncestors);
        if (encoded !== item) changed = true;
        copy[i] = encoded;
      }
      nextAncestors.delete(value);
      return changed ? copy : value;
    }
    if (Object.prototype.toString.call(value) !== "[object Object]") {
      return value;
    }
    const nextAncestors = ancestors || new Set();
    nextAncestors.add(value);
    let changed = false;
    const copy = {};
    for (const key of Object.keys(value)) {
      const prop = value[key];
      const encoded = encodeBridgeValue(prop, nextAncestors);
      if (encoded !== prop) changed = true;
      copy[key] = encoded;
    }
    nextAncestors.delete(value);
    return changed ? copy : value;
  }

  function postBridge(operation, channel, payload) {
    return new Promise((resolve, reject) => {
      const id = ++nextId;
      const bodyObj = { operation };
      if (channel !== undefined) bodyObj.channel = channel;
      if (payload !== undefined) bodyObj.payload = encodeBridgeValue(payload);
      const body = JSON.stringify(bodyObj);
      const message = JSON.stringify([id, body]);
      const cap = LARGE_PAYLOAD_CHANNELS.has(channel) ? LARGE_MAX_PAYLOAD_BYTES : DEFAULT_MAX_PAYLOAD_BYTES;
      if (new TextEncoder().encode(message).length > cap) {
        reject(new Error("Invalid bridge request"));
        return;
      }
      pending.set(id, { resolve, reject });
      try {
        window.ipc.postMessage(message);
      } catch (error) {
        pending.delete(id);
        reject(error);
      }
    });
  }

  function invoke(channel, payload) {
    return postBridge("invoke", channel, payload ?? null);
  }

  function send(channel, payload) {
    const bodyObj = { operation: "send", channel };
    if (payload !== undefined) bodyObj.payload = payload;
    try {
      window.ipc.postMessage(JSON.stringify([null, JSON.stringify(bodyObj)]));
    } catch { /* ignored */ }
  }

  Object.defineProperty(window, "__morrowFixtureReply", {
    value(id, reply) {
      const request = pending.get(id);
      if (!request) return;
      pending.delete(id);
      if ("error" in reply) request.reject(new Error(reply.error));
      else request.resolve(reply.value);
    },
  });

  if (isReceipt) {
    Object.defineProperty(window, "receiptPdf", {
      value: Object.freeze({
        bytes: async () => {
          const data = await invoke("receipt-pdf:bytes");
          return data === null ? null : Uint8Array.from(data);
        },
        ready: () => invoke("receipt-pdf:ready"),
        save: () => invoke("receipt-pdf:save"),
        cancel: () => invoke("receipt-pdf:cancel"),
      }),
    });
  } else if (isAiSetup) {
    Object.defineProperty(window, "aiSetup", {
      value: Object.freeze({
        get: () => invoke("host:aiGetConfig"),
        save: input => invoke("host:aiSaveConfig", input),
        test: input => invoke("host:aiTest", input),
        listModels: input => invoke("host:aiListModels", input),
        consentStatus: () => invoke("host:aiConsentStatus"),
        consentGrant: input => invoke("host:aiConsentGrant", input),
        consentRevoke: () => invoke("host:aiConsentRevoke"),
        chatgptStatus: () => invoke("host:chatgptStatus"),
        chatgptStart: input => invoke("host:chatgptStart", input),
        chatgptCallback: url => invoke("host:chatgptCallback", url),
        chatgptCancel: () => invoke("host:chatgptCancel"),
        chatgptSignOut: id => invoke("host:chatgptSignOut", id),
        chatgptSelect: id => invoke("host:chatgptSelect", id),
        chatgptPreferences: input => invoke("host:chatgptPreferences", input),
        chatgptResumeUsage: () => invoke("host:chatgptResumeUsage"),
      }),
    });
  } else {
    const baseSubscribe = installFixtureEvents();
    const busListeners = new Map(EVENT_CHANNELS.map(ch => [ch, new Set()]));
    let documentActive = true;

    const emitBus = (channel, data) => {
      const handlers = busListeners.get(channel);
      if (!handlers) return;
      for (const listener of [...handlers]) {
        if (!handlers.has(listener) || !documentActive) continue;
        try {
          listener(data);
        } catch (error) {
          reportError(error);
        }
      }
    };

    const channelSubs = new Map(EVENT_CHANNELS.map(ch => [ch, { subId: null, pending: false }]));
    const sendUnsubscribe = subId => {
      const body = JSON.stringify({ operation: "unsubscribe", subscriptionId: subId });
      try {
        window.ipc.postMessage(JSON.stringify([null, body]));
      } catch { /* ignored */ }
    };

    if (typeof window.addEventListener === "function") {
      window.addEventListener("pagehide", () => {
        documentActive = false;
        for (const handlers of busListeners.values()) handlers.clear();
        for (const subState of channelSubs.values()) {
          subState.subId = null;
          subState.pending = false;
        }
        try {
          window.ipc.postMessage(JSON.stringify([null, JSON.stringify({ operation: "navigate" })]));
        } catch { /* ignored */ }
      }, { once: true });
    }

    Object.defineProperties(window, {
      __morrowDeliverEvents: {
        value(batch) {
          if (!Array.isArray(batch) || !documentActive) return;
          for (const item of batch) {
            if (item && typeof item.channel === "string") {
              emitBus(item.channel, item.payload);
            }
          }
        },
      },
      __morrowLiveTranslateEvent: { value: data => emitBus("mail:translate:event", data) },
      __morrowLiveDraftWriteEvent: { value: data => emitBus("aiDraftWrite:event", data) },
      __morrowLiveUpdateState: { value: data => emitBus("host:updateState", data) },
      __morrowLiveUpdatePrepareForInstall: { value: data => emitBus("host:updatePrepareForInstall", data) },
      __morrowLiveUpdateResume: { value: data => emitBus("host:updateResume", data) },
      __morrowLiveReaderOpenFailed: { value: data => emitBus("reader:openFailed", data) },
    });

    const subscribe = (channel, handler) => {
      if (!EVENT_SET.has(channel) || typeof handler !== "function" || !documentActive) return () => {};
      const handlers = busListeners.get(channel);
      const subState = channelSubs.get(channel);
      let active = true;
      const listener = data => {
        if (!active || !documentActive) return;
        handler(data);
      };
      const baseUnsub = baseSubscribe(channel, listener);
      handlers.add(listener);
      if (subState.subId === null && !subState.pending) {
        subState.pending = true;
        postBridge("subscribe", channel).then(
          res => {
            subState.pending = false;
            const subId = res && typeof res === "object" ? res.subscriptionId : res;
            if (typeof subId !== "number" || !documentActive) return;
            if (handlers.size === 0) {
              sendUnsubscribe(subId);
            } else {
              subState.subId = subId;
            }
          },
          () => {
            subState.pending = false;
          },
        );
      }
      return () => {
        if (!active) return;
        active = false;
        handlers.delete(listener);
        baseUnsub();
        if (handlers.size === 0 && subState.subId !== null) {
          const subId = subState.subId;
          subState.subId = null;
          sendUnsubscribe(subId);
        }
      };
    };

    Object.defineProperty(window, "morrow", {
      value: Object.freeze({
        invoke,
        reportUpdateReady() {
          send("host:updateStartupReady");
        },
        replyUpdatePreparation(payload) {
          if (typeof payload?.nonce === "string" && typeof payload.ok === "boolean") {
            send("host:updatePrepared", { nonce: payload.nonce, ok: payload.ok });
          }
        },
        replyQuitScheduledShown(payload) {
          if (typeof payload?.nonce === "string" && payload.nonce) {
            send("app:quitScheduledShown", { nonce: payload.nonce });
          }
        },
        replyQuitScheduled(payload) {
          const choice = payload?.choice;
          if (typeof payload?.nonce === "string" && payload.nonce &&
              (choice === "quit" || choice === "stay" || choice === "view")) {
            send("app:quitScheduledChoice", { nonce: payload.nonce, choice });
          }
        },
        openComposeWindow: seed => invoke("compose:open", seed),
        pullComposeSeed: () => invoke("compose:pullSeed"),
        setComposeTitle: title => invoke("compose:setTitle", typeof title === "string" ? title : ""),
        allowComposeClose() {
          send("compose:allowClose");
        },
        openTranslateWindow: seed => invoke("translate:open", seed),
        pullTranslateSeed: () => invoke("translate:pullSeed"),
        reportTranslate: payload => invoke("translate:report", payload),
        openReaderWindow: seed => invoke("reader:open", seed),
        openEmailForReader: payload => invoke(
          "mail:openEmail",
          payload && typeof payload === "object" && !Array.isArray(payload)
            ? { ...payload, bindReaderLocalLink: true }
            : { bindReaderLocalLink: true },
        ),
        pullReaderSeed: () => invoke("reader:pullSeed"),
        arrangeReaderPair: () => invoke("reader:arrangePair"),
        on: subscribe,
      }),
    });
  }

  // The development host appends this hook only for --smoke.
  if (!isReceipt && !isAiSetup && typeof runTemplatesSmoke === "function") {
    window.addEventListener("load", () => {
      const finish = result => window.ipc.postMessage(JSON.stringify([0, JSON.stringify(result)]));
      runTemplatesSmoke().then(
        result => finish({ Ok: result }),
        error => finish({ Err: String(error) }),
      );
    }, { once: true });
  }
}
