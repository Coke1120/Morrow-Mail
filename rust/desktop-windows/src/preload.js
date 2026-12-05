const mainEntry = "https://morrow.localhost/renderer/index.html";
const readerEntry = mainEntry + "?role=reader";
const translateEntry = mainEntry + "?role=translate";
const composeEntry = mainEntry + "?role=compose";
const receiptEntry = "https://morrow.localhost/renderer/receipt-pdf-preview.html";
const isReceipt = location.href === receiptEntry;
if (window === window.top && [mainEntry, readerEntry, composeEntry, translateEntry, receiptEntry].includes(location.href)) {
  const pending = new Map();
  let nextId = 0;

  function invoke(channel, payload) {
    return new Promise((resolve, reject) => {
      const id = ++nextId;
      const body = JSON.stringify({ operation: "invoke", channel, payload: payload ?? null });
      const message = JSON.stringify([id, body]);
      // Bound the transport in UTF-8; Rust separately checks the request body.
      const limit = [
        "compose:open",
        "compose:setTitle",
        "compose:translateSelection",
        "translate:open",
        "translate:report",
        "mail:translateStart",
        "aiDraftWrite:start",
      ].includes(channel) ? 32_000_000 : 8300;
      if (new TextEncoder().encode(message).length > limit) {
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

  Object.defineProperty(window, "__morrowFixtureReply", {
    value(id, reply) {
      const request = pending.get(id);
      if (!request) return;
      pending.delete(id);
      if ("error" in reply) request.reject(new Error(reply.error));
      else request.resolve(reply.value);
    },
  });

  const baseSubscribe = installFixtureEvents();
  const liveListeners = new Map([
    ["mail:translate:event", new Set()],
    ["aiDraftWrite:event", new Set()],
    ["host:updateState", new Set()],
    ["host:updatePrepareForInstall", new Set()],
    ["host:updateResume", new Set()],
  ]);
  if (typeof window.dispatchEvent === "function") {
    window.addEventListener("pagehide", () => {
      for (const handlers of liveListeners.values()) handlers.clear();
    }, { once: true });
  }
  const emitLive = (channel, data) => {
    const handlers = liveListeners.get(channel);
    if (!handlers) return;
    for (const listener of [...handlers]) {
      if (!handlers.has(listener)) continue;
      try {
        listener(data);
      } catch (error) {
        reportError(error);
      }
    }
  };
  Object.defineProperties(window, {
    __morrowLiveTranslateEvent: { value: data => emitLive("mail:translate:event", data) },
    __morrowLiveDraftWriteEvent: { value: data => emitLive("aiDraftWrite:event", data) },
    __morrowLiveUpdateState: { value: data => emitLive("host:updateState", data) },
    __morrowLiveUpdatePrepareForInstall: { value: data => emitLive("host:updatePrepareForInstall", data) },
    __morrowLiveUpdateResume: { value: data => emitLive("host:updateResume", data) },
  });
  const subscribe = (channel, handler) => {
    const handlers = liveListeners.get(channel);
    if (!handlers || typeof handler !== "function") return baseSubscribe(channel, handler);
    const listener = data => handler(data);
    handlers.add(listener);
    return () => handlers.delete(listener);
  };

  if (isReceipt) Object.defineProperty(window, "receiptPdf", {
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
  else Object.defineProperty(window, "morrow", {
    value: Object.freeze({
      invoke,
      reportUpdateReady() {
        const body = JSON.stringify({ operation: "send", channel: "host:updateStartupReady" });
        window.ipc.postMessage(JSON.stringify([null, body]));
      },
      replyUpdatePreparation(payload) {
        if (typeof payload?.nonce === "string" && typeof payload.ok === "boolean") {
          const body = JSON.stringify({
            operation: "send",
            channel: "host:updatePrepared",
            payload: { nonce: payload.nonce, ok: payload.ok },
          });
          window.ipc.postMessage(JSON.stringify([null, body]));
        }
      },
      openComposeWindow: seed => invoke("compose:open", seed),
      pullComposeSeed: () => invoke("compose:pullSeed"),
      setComposeTitle: title => invoke("compose:setTitle", typeof title === "string" ? title : ""),
      allowComposeClose() {
        const body = JSON.stringify({ operation: "send", channel: "compose:allowClose" });
        window.ipc.postMessage(JSON.stringify([null, body]));
      },
      openTranslateWindow: seed => invoke("translate:open", seed),
      pullTranslateSeed: () => invoke("translate:pullSeed"),
      reportTranslate: payload => invoke("translate:report", payload),
      openReaderWindow: seed => invoke("reader:open", seed),
      pullReaderSeed: () => invoke("reader:pullSeed"),
      on: subscribe,
    }),
  });

  // The development host appends this hook only for --smoke.
  if (!isReceipt && typeof runTemplatesSmoke === "function") {
    window.addEventListener("load", () => {
      const finish = result => window.ipc.postMessage(JSON.stringify([0, JSON.stringify(result)]));
      runTemplatesSmoke().then(
        result => finish({ Ok: result }),
        error => finish({ Err: String(error) }),
      );
    }, { once: true });
  }
}
