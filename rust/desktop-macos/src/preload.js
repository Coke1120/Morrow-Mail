if (location.href === "morrow://local/renderer/index.html") {
  const bridge = window.webkit.messageHandlers.morrow;
  Object.defineProperty(window, "morrow", {
    value: Object.freeze({
      invoke: (channel, payload) => bridge.postMessage({ channel, payload: payload ?? null })
        .catch(error => { throw new Error(String(error.message ?? error)); }),
      on: installFixtureEvents(),
    }),
  });
}
