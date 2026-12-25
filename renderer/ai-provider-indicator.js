// A local configuration read identifies the saved billing path near AI work.
(function () {
  const FOCUS_COOLDOWN_MS = 15_000;
  let revision = 0;
  let lastRefreshAt = 0;
  function paint(config) {
    revision++;
    for (const node of document.querySelectorAll("[data-ai-provider]")) node.hidden = config?.authMode !== "chatgpt";
  }
  async function refresh() {
    const current = ++revision;
    lastRefreshAt = Date.now();
    try {
      const config = await window.morrow.invoke("host:aiGetConfig");
      if (current === revision) paint(config);
    } catch { /* no provider claim when local configuration is unavailable */ }
  }
  function refreshPassive() {
    if (Date.now() - lastRefreshAt < FOCUS_COOLDOWN_MS) return;
    void refresh();
  }
  window.morrowAiIndicator = { paint, refresh };
  window.addEventListener("focus", refreshPassive);
  document.addEventListener("visibilitychange", () => { if (!document.hidden) refreshPassive(); });
  void refresh();
})();
