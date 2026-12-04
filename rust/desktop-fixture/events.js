function installFixtureEvents() {
  const listeners = new Set();
  window.addEventListener("pagehide", () => listeners.clear(), { once: true });

  Object.defineProperty(window, "__morrowFixtureSyncStatus", {
    value(data) {
      for (const listener of [...listeners]) {
        if (!listeners.has(listener)) continue;
        try {
          listener(data);
        } catch (error) {
          reportError(error);
        }
      }
    },
  });

  return (channel, handler) => {
    if (channel !== "mail:syncStatus" || typeof handler !== "function") return () => {};
    const listener = data => handler(data);
    listeners.add(listener);
    return () => listeners.delete(listener);
  };
}
