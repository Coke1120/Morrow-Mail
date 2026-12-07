(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else {
    root.morrowWindowScripts = api;
    if (typeof document === "object") api.mountWindowScripts(document, root);
  }
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  const SUBWINDOW_ROLES = new Set(["reader", "compose", "translate"]);

  function normalizeWindowRole(role) {
    return SUBWINDOW_ROLES.has(role) ? role : "main";
  }

  function detectWindowRole(doc, win) {
    const datasetRole = doc?.documentElement?.dataset?.window;
    if (SUBWINDOW_ROLES.has(datasetRole)) return datasetRole;
    try {
      const search = win?.location?.search;
      if (typeof search === "string" && search) {
        const paramRole = new URLSearchParams(search).get("role");
        if (SUBWINDOW_ROLES.has(paramRole)) return paramRole;
      }
    } catch { /* non-browser contexts may omit window.location */ }
    return "main";
  }

  function readScriptManifest(doc) {
    const node = doc?.getElementById?.("renderer-script-manifest");
    if (!node || !node.textContent) return null;
    try {
      const parsed = JSON.parse(node.textContent);
      return parsed && Array.isArray(parsed.scripts) ? parsed : null;
    } catch {
      return null;
    }
  }

  function scriptsForRole(role, manifest) {
    const target = normalizeWindowRole(role);
    const entries = Array.isArray(manifest?.scripts) ? manifest.scripts : [];
    const list = [];
    for (const entry of entries) {
      if (!entry || typeof entry.src !== "string" || !entry.src) continue;
      if (target === "main" || (Array.isArray(entry.roles) && entry.roles.includes(target))) {
        list.push(entry.src);
      }
    }
    return list;
  }

  function mountWindowScripts(doc, win) {
    const manifest = readScriptManifest(doc);
    if (!manifest) return [];
    const role = detectWindowRole(doc, win);
    const list = scriptsForRole(role, manifest);
    const parent = doc.body || doc.documentElement;
    if (!parent || typeof doc.createElement !== "function") return list;
    const frag = typeof doc.createDocumentFragment === "function" ? doc.createDocumentFragment() : null;
    for (const src of list) {
      const script = doc.createElement("script");
      script.src = src;
      script.async = false;
      (frag || parent).appendChild(script);
    }
    if (frag) parent.appendChild(frag);
    return list;
  }

  return {
    SUBWINDOW_ROLES,
    normalizeWindowRole,
    detectWindowRole,
    readScriptManifest,
    scriptsForRole,
    mountWindowScripts,
  };
});
