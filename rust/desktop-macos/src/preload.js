const mainEntry = "morrow://local/renderer/index.html";
const readerEntry = mainEntry + "?role=reader";
if ((location.href === mainEntry || location.href === readerEntry)) {
  const bridge = window.webkit.messageHandlers.morrow;
  Object.defineProperty(window, "morrow", {
    value: Object.freeze({
      invoke: (channel, payload) => bridge.postMessage({ channel, payload: payload ?? null })
        .catch(error => { throw new Error(String(error.message ?? error)); }),
      openReaderWindow: seed => window.morrow.invoke("reader:open", seed),
      pullReaderSeed: () => window.morrow.invoke("reader:pullSeed"),
      on: installFixtureEvents(),
    }),
  });
}
