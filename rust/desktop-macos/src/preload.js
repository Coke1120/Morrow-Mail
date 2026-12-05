const mainEntry = "morrow://local/renderer/index.html";
const rendererEntries = [mainEntry, ...["reader", "compose", "translate"].map(role => mainEntry + "?role=" + role)];
const bridge = window.webkit.messageHandlers.morrow;

function request(operation, channel, args = []) {
  if (args.length > 1) return Promise.reject(new TypeError("Invalid payload"));
  const body = { operation, channel };
  if (args.length) body.payload = args[0] ?? null;
  return bridge.postMessage(body).catch(error => { throw new Error(String(error.message ?? error)); });
}

if (location.href === "morrow://local/renderer/receipt-pdf-preview.html") {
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
} else if (rendererEntries.includes(location.href)) {
  const invoke = (channel, ...args) => request("invoke", channel, args);
  const subscribe = installFixtureEvents();
  let documentActive = true;
  window.addEventListener("pagehide", () => { documentActive = false; }, { once: true });
  Object.defineProperty(window, "morrow", {
    value: Object.freeze({
      invoke,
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
      pullReaderSeed: () => invoke("reader:pullSeed"),
      on(channel, handler) {
        if (typeof channel !== "string" || typeof handler !== "function") return () => {};
        const admitted = request("subscribe", channel).catch(() => false);
        let active = true;
        const unsubscribe = subscribe(channel, async data => {
          if (await admitted && active && documentActive) {
            try {
              handler(data);
            } catch (error) {
              reportError(error);
            }
          }
        });
        return () => { active = false; unsubscribe(); };
      },
    }),
  });
}
