(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowMailboxRoles = api;
})(typeof window === "object" ? window : globalThis, function () {
  const GMAIL_ALL_PATHS = ["[Gmail]/All Mail", "[Google Mail]/All Mail"];

  function firstNonBlank() {
    for (let i = 0; i < arguments.length; i += 1) {
      const value = arguments[i];
      if (typeof value === "string") {
        const trimmed = value.trim();
        if (trimmed) return trimmed;
      }
    }
    return "";
  }

  function isGmailAllPath(value) {
    if (typeof value !== "string") return false;
    const clean = value.trim().toLowerCase();
    return clean === "[gmail]/all mail" || clean === "[google mail]/all mail";
  }

  function isAllMail(folder) {
    if (!folder || typeof folder !== "object") return false;
    if (firstNonBlank(folder.wellKnownName, folder.well_known, folder.wellKnown).toLowerCase() === "all") return true;
    return isGmailAllPath(firstNonBlank(folder.path, folder.id));
  }

  function allMailLabel(folder) {
    if (!folder || typeof folder !== "object") return "";
    const raw = (typeof folder.name === "string" && folder.name.trim())
      ? folder.name
      : (typeof folder.label === "string" && folder.label.trim())
        ? folder.label
        : "";
    if (!isAllMail(folder)) return raw;
    const trimmed = raw.trim();
    return (!trimmed || isGmailAllPath(trimmed)) ? "All Mail" : trimmed;
  }

  return { GMAIL_ALL_PATHS: GMAIL_ALL_PATHS, isGmailAllPath: isGmailAllPath, isAllMail: isAllMail, allMailLabel: allMailLabel };
});
