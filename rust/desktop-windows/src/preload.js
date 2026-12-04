const mainEntry = "https://morrow.localhost/renderer/index.html";
const readerEntry = mainEntry + "?role=reader";
if (window === window.top && (location.href === mainEntry || location.href === readerEntry)) {
  const pending = new Map();
  let nextId = 0;

  Object.defineProperty(window, "__morrowFixtureReply", {
    value(id, reply) {
      const request = pending.get(id);
      if (!request) return;
      pending.delete(id);
      if ("error" in reply) request.reject(new Error(reply.error));
      else request.resolve(reply.value);
    },
  });

  Object.defineProperty(window, "morrow", {
    value: Object.freeze({
      invoke(channel, payload) {
        return new Promise((resolve, reject) => {
          const id = ++nextId;
          const body = JSON.stringify({ channel, payload: payload ?? null });
          const message = JSON.stringify([id, body]);
          // Bound the transport in UTF-8; Rust separately checks the request body.
          if (new TextEncoder().encode(message).length > 8300) {
            reject(new Error("Invalid bridge request"));
            return;
          }
          window.ipc.postMessage(message);
          pending.set(id, { resolve, reject });
        });
      },
      openReaderWindow: seed => window.morrow.invoke("reader:open", seed),
      pullReaderSeed: () => window.morrow.invoke("reader:pullSeed"),
      on: installFixtureEvents(),
    }),
  });

  // The development host appends this hook only for --smoke.
  if (typeof runTemplatesSmoke === "function") {
    window.addEventListener("load", () => {
      const finish = result => window.ipc.postMessage(JSON.stringify([0, JSON.stringify(result)]));
      runTemplatesSmoke().then(
        result => finish({ Ok: result }),
        error => finish({ Err: String(error) }),
      );
    }, { once: true });
  }
}
