const mainEntry = "morrow://local/renderer/index.html";
const readerEntry = mainEntry + "?role=reader";
const translateEntry = mainEntry + "?role=translate";
const composeEntry = mainEntry + "?role=compose";
if ((location.href === mainEntry || location.href === readerEntry || location.href === composeEntry || location.href === translateEntry)) {
  const bridge = window.webkit.messageHandlers.morrow;
  Object.defineProperty(window, "morrow", {
    value: Object.freeze({
      invoke: (channel, payload) => bridge.postMessage({ channel, payload: payload ?? null })
        .catch(error => { throw new Error(String(error.message ?? error)); }),
      openComposeWindow: seed => window.morrow.invoke("compose:open", seed),
      pullComposeSeed: () => window.morrow.invoke("compose:pullSeed"),
      setComposeTitle: title => window.morrow.invoke("compose:setTitle", typeof title === "string" ? title : ""),
      allowComposeClose() {
        window.morrow.invoke("compose:allowClose").catch(() => {});
      },
      openTranslateWindow: seed => window.morrow.invoke("translate:open", seed),
      pullTranslateSeed: () => window.morrow.invoke("translate:pullSeed"),
      reportTranslate: payload => window.morrow.invoke("translate:report", payload),
      openReaderWindow: seed => window.morrow.invoke("reader:open", seed),
      pullReaderSeed: () => window.morrow.invoke("reader:pullSeed"),
      on: installFixtureEvents(),
    }),
  });
}
