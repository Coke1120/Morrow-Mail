function installFixtureEvents() {
  const listeners = new Map([
    ["mail:syncStatus", new Set()],
    ["compose:requestClose", new Set()],
    ["translate:update", new Set()],
  ]);
  window.addEventListener("pagehide", () => {
    for (const handlers of listeners.values()) handlers.clear();
  }, { once: true });

  function emit(channel, data) {
    const handlers = listeners.get(channel);
    for (const listener of [...handlers]) {
      if (!handlers.has(listener)) continue;
      try {
        listener(data);
      } catch (error) {
        reportError(error);
      }
    }
  }

  Object.defineProperties(window, {
    __morrowFixtureSyncStatus: { value: data => emit("mail:syncStatus", data) },
    __morrowFixtureTranslateUpdate: { value: data => emit("translate:update", data) },
    __morrowFixtureRequestComposeClose: { value: () => emit("compose:requestClose") },
  });

  return (channel, handler) => {
    const handlers = listeners.get(channel);
    if (!handlers || typeof handler !== "function") return () => {};
    const listener = data => handler(data);
    handlers.add(listener);
    return () => handlers.delete(listener);
  };
}
