const mainEntry = "morrow://local/renderer/index.html";
const rendererEntries = [mainEntry, ...["reader", "compose", "translate"].map(role => mainEntry + "?role=" + role)];
const aiSetupEntry = "morrow://local/renderer/ai-setup.html";
const receiptEntry = "morrow://local/renderer/receipt-pdf-preview.html";
const bridge = window.webkit.messageHandlers.morrow;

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

function request(operation, channel, args = []) {
  if (args.length > 1) return Promise.reject(new TypeError("Invalid payload"));
  const body = { operation, channel };
  if (args.length) body.payload = encodeBridgeValue(args[0] ?? null);
  return bridge.postMessage(body).catch(error => { throw new Error(String(error.message ?? error)); });
}

if (typeof document !== "undefined") {
  // Prevent <input type="file"> cancel events from bubbling to ancestor <dialog> elements.
  document.addEventListener("cancel", event => {
    const target = event.target;
    if (target && target.tagName === "INPUT" && target.type === "file") {
      event.stopPropagation();
    }
  }, true);
}

if (location.href === receiptEntry) {
  Object.defineProperty(window, "receiptPdf", {
    value: Object.freeze({
      bytes: async () => {
        const data = await request("invoke", "receipt-pdf:bytes");
        return data === null ? null : Uint8Array.from(atob(data), byte => byte.charCodeAt(0));
      },
      ready: () => request("invoke", "receipt-pdf:ready"),
      save: () => request("invoke", "receipt-pdf:save"),
      cancel: () => request("invoke", "receipt-pdf:cancel"),
    }),
  });
} else if (location.href === aiSetupEntry) {
  const invoke = (channel, ...args) => request("invoke", channel, args);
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
} else if (rendererEntries.includes(location.href)) {
  const invoke = (channel, ...args) => request("invoke", channel, args);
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

  const channelSubs = new Map(EVENT_CHANNELS.map(ch => [ch, { subId: null, pending: false }]));
  const sendUnsubscribe = subId => {
    bridge.postMessage({ operation: "unsubscribe", subscriptionId: subId }).catch(() => {});
  };

  window.addEventListener("pagehide", () => {
    documentActive = false;
    for (const handlers of busListeners.values()) handlers.clear();
    for (const subState of channelSubs.values()) {
      subState.subId = null;
      subState.pending = false;
    }
    bridge.postMessage({ operation: "navigate" }).catch(() => {});
  }, { once: true });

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
      bridge.postMessage({ operation: "subscribe", channel }).then(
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
        request("send", "host:updateStartupReady").catch(() => {});
      },
      replyUpdatePreparation(payload) {
        if (typeof payload?.nonce === "string" && typeof payload.ok === "boolean") {
          request("send", "host:updatePrepared", [{ nonce: payload.nonce, ok: payload.ok }]).catch(() => {});
        }
      },
      replyQuitScheduledShown(payload) {
        if (typeof payload?.nonce === "string" && payload.nonce) {
          request("send", "app:quitScheduledShown", [{ nonce: payload.nonce }]).catch(() => {});
        }
      },
      replyQuitScheduled(payload) {
        const choice = payload?.choice;
        if (typeof payload?.nonce === "string" && payload.nonce &&
            (choice === "quit" || choice === "stay" || choice === "view")) {
          request("send", "app:quitScheduledChoice", [{ nonce: payload.nonce, choice }]).catch(() => {});
        }
      },
      openComposeWindow: seed => invoke("compose:open", seed),
      pullComposeSeed: () => invoke("compose:pullSeed"),
      setComposeTitle: title => invoke("compose:setTitle", typeof title === "string" ? title : ""),
      allowComposeClose() {
        request("send", "compose:allowClose").catch(() => {});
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

  if (location.href === mainEntry + "?role=reader" || location.href === mainEntry + "?role=translate") {
    Object.defineProperty(window, "close", {
      configurable: true,
      writable: true,
      value: () => {
        request("invoke", "host:closeSecondaryWindow").catch(() => {});
      },
    });
  }
}
