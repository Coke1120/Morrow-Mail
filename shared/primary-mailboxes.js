(function (root, factory) {
  const roles = typeof module === "object" && module.exports
    ? require("./mailbox-roles")
    : root.morrowMailboxRoles;
  const api = factory(roles || {});
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowPrimaryMailboxes = api;
})(typeof window === "object" ? window : globalThis, function (roles) {
  function isGmailAllPath(value) {
    if (roles && typeof roles.isGmailAllPath === "function") return roles.isGmailAllPath(value);
    if (typeof value !== "string") return false;
    const clean = value.trim().toLowerCase();
    return clean === "[gmail]/all mail" || clean === "[google mail]/all mail";
  }

  function cleanId(value) {
    if (typeof value !== "string" && !(typeof value === "number" && Number.isFinite(value))) return "";
    const raw = String(value);
    if (/[\u0000-\u001f\u007f]/.test(raw)) return "";
    return raw.trim();
  }

  function isGmailAccount(account) {
    if (!account || typeof account !== "object" || Array.isArray(account)) return false;
    return [account.platform, account.imapSmtpProfile, account.profile].some(
      (value) => typeof value === "string" && value.trim().toLowerCase() === "gmail"
    );
  }

  function folderPath(folder) {
    if (!folder || typeof folder !== "object") return "";
    return cleanId(folder.path) || cleanId(folder.id);
  }

  function folderWell(folder) {
    if (!folder || typeof folder !== "object") return "";
    const candidates = [folder.wellKnownName, folder.well_known, folder.wellKnown];
    for (let i = 0; i < candidates.length; i += 1) {
      if (typeof candidates[i] === "string") {
        const trimmed = candidates[i].trim();
        if (trimmed) return trimmed.toLowerCase();
      }
    }
    return "";
  }

  function folderList(folders) {
    return Array.isArray(folders) ? folders.filter((folder) => folder && typeof folder === "object") : [];
  }

  // Gmail's primary mailbox is All Mail. Every other account stays on Inbox.
  // A Gmail row with no All Mail folder yet uses Inbox so that account is not blank.
  function choosePrimary(account, folders) {
    const list = folderList(folders);
    if (isGmailAccount(account)) {
      const byWell = list.find((folder) => folderWell(folder) === "all" && folderPath(folder));
      if (byWell) return { folder: byWell, role: "all" };
      const byPath = list.find((folder) => isGmailAllPath(folderPath(folder)));
      if (byPath) return { folder: byPath, role: "all" };
    }
    const inboxWell = list.find((folder) => folderWell(folder) === "inbox" && folderPath(folder));
    if (inboxWell) return { folder: inboxWell, role: "inbox" };
    const inboxPath = list.find((folder) => folderPath(folder).toUpperCase() === "INBOX");
    if (inboxPath) return { folder: inboxPath, role: "inbox" };
    return null;
  }

  function primaryMailbox(account, folders) {
    if (!account || typeof account !== "object" || Array.isArray(account)) return null;
    const accountId = cleanId(account.id);
    if (!accountId) return null;
    const chosen = choosePrimary(account, folders);
    if (!chosen) return null;
    return { accountId: accountId, path: folderPath(chosen.folder), role: chosen.role };
  }

  function primaryMailboxes(accounts, foldersOf) {
    const list = Array.isArray(accounts) ? accounts : [];
    const read = typeof foldersOf === "function" ? foldersOf : function () { return []; };
    const out = [];
    for (let i = 0; i < list.length; i += 1) {
      const account = list[i];
      if (!account || typeof account !== "object" || Array.isArray(account) || !cleanId(account.id)) continue;
      const row = primaryMailbox(account, read(account));
      if (row) out.push(row);
    }
    return out;
  }

  function parseNonNegativeCount(value) {
    if (typeof value === "number") return Number.isFinite(value) && value >= 0 ? value : null;
    if (typeof value === "string") {
      const trimmed = value.trim();
      if (!trimmed) return null;
      const count = Number(trimmed);
      return Number.isFinite(count) && count >= 0 ? count : null;
    }
    return null;
  }

  function folderUnread(folder) {
    if (!folder || typeof folder !== "object") return 0;
    const primary = parseNonNegativeCount(folder.unreadCount);
    if (primary !== null) return primary;
    const fallback = parseNonNegativeCount(folder.unread);
    return fallback !== null ? fallback : 0;
  }

  function sumUnread(accounts, foldersOf) {
    const list = Array.isArray(accounts) ? accounts : [];
    const read = typeof foldersOf === "function" ? foldersOf : function () { return []; };
    return list.reduce((sum, account) => {
      if (!account || typeof account !== "object" || Array.isArray(account)) return sum;
      const cached = typeof account.cachedPrimaryUnreadCount === "number"
        && Number.isFinite(account.cachedPrimaryUnreadCount)
        && account.cachedPrimaryUnreadCount >= 0
        ? account.cachedPrimaryUnreadCount
        : null;
      if (cached !== null) return sum + cached;
      const chosen = choosePrimary(account, read(account));
      if (chosen) return sum + folderUnread(chosen.folder);
      const fallback = parseNonNegativeCount(account.unreadCount);
      return sum + (fallback !== null ? fallback : 0);
    }, 0);
  }

  return {
    isGmailAccount: isGmailAccount,
    primaryMailbox: primaryMailbox,
    primaryMailboxes: primaryMailboxes,
    sumUnread: sumUnread,
  };
});
