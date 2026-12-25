(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowFavoriteFolders = api;
})(typeof window === "object" ? window : globalThis, function () {
  "use strict";

  const STORAGE_KEY = "morrow.favoriteFolders.v1";
  const COLLAPSED_KEY = "morrow.favoriteFoldersCollapsed.v1";
  const MAX_FAVORITES = 100;
  const MAX_ACCOUNT = 200;
  const MAX_FOLDER = 500;

  function cleanId(value, max) {
    if (typeof value !== "string") return "";
    const id = value.trim();
    if (!id || id.length > max) return "";
    if (id === "__proto__" || id === "constructor" || id === "prototype") return "";
    return id;
  }

  function normalizeItem(entry) {
    if (!entry || typeof entry !== "object" || Array.isArray(entry)) return null;
    const accountId = cleanId(entry.accountId, MAX_ACCOUNT);
    const folderId = cleanId(entry.folderId, MAX_FOLDER);
    if (!accountId || !folderId) return null;
    const providerId = cleanId(entry.providerId, MAX_FOLDER);
    return providerId
      ? { accountId, folderId, providerId }
      : { accountId, folderId };
  }

  function sameTarget(entry, accountId, folderId, providerId) {
    if (!entry || entry.accountId !== accountId) return false;
    if (entry.folderId === folderId) return true;
    return !!(providerId && entry.providerId && entry.providerId === providerId);
  }

  function normalize(list) {
    if (!Array.isArray(list)) return [];
    const out = [];
    const seenFolder = new Set();
    const seenProvider = new Set();
    for (const raw of list) {
      const item = normalizeItem(raw);
      if (!item) continue;
      const folderKey = item.accountId + "\0" + item.folderId;
      const providerKey = item.providerId ? item.accountId + "\0" + item.providerId : "";
      if (seenFolder.has(folderKey) || (providerKey && seenProvider.has(providerKey))) continue;
      seenFolder.add(folderKey);
      if (providerKey) seenProvider.add(providerKey);
      out.push(item);
      if (out.length >= MAX_FAVORITES) break;
    }
    return out;
  }

  function read(storage) {
    if (!storage || typeof storage.getItem !== "function") return [];
    try {
      const raw = storage.getItem(STORAGE_KEY);
      if (!raw) return [];
      return normalize(JSON.parse(raw));
    } catch {
      return [];
    }
  }

  function write(storage, list) {
    const next = normalize(list);
    if (!storage || typeof storage.setItem !== "function") return next;
    try {
      storage.setItem(STORAGE_KEY, JSON.stringify(next));
    } catch {
      /* Keep in-memory state if storage is unavailable. */
    }
    return next;
  }

  function readCollapsed(storage) {
    if (!storage || typeof storage.getItem !== "function") return false;
    try {
      return storage.getItem(COLLAPSED_KEY) === "1";
    } catch {
      return false;
    }
  }

  function writeCollapsed(storage, collapsed) {
    const on = collapsed === true;
    if (!storage || typeof storage.setItem !== "function") return on;
    try {
      storage.setItem(COLLAPSED_KEY, on ? "1" : "0");
    } catch {
      /* Keep in-memory state if storage is unavailable. */
    }
    return on;
  }

  function firstText(...values) {
    for (const value of values) {
      if (typeof value !== "string" && typeof value !== "number") continue;
      const text = String(value).trim();
      if (text) return text;
    }
    return "";
  }

  function accountIdOf(account) {
    if (!account || (typeof account.id !== "string" && typeof account.id !== "number")) return "";
    return cleanId(String(account.id), MAX_ACCOUNT);
  }

  function folderIdOf(folder) {
    if (!folder || (typeof folder.id !== "string" && typeof folder.id !== "number")) return "";
    return cleanId(String(folder.id), MAX_FOLDER);
  }

  function providerIdOf(folder) {
    if (!folder || (typeof folder.providerId !== "string" && typeof folder.providerId !== "number")) return "";
    return cleanId(String(folder.providerId), MAX_FOLDER);
  }

  function isPinned(list, accountId, folderId, providerId = "") {
    const acct = cleanId(accountId, MAX_ACCOUNT);
    const fold = cleanId(folderId, MAX_FOLDER);
    const prov = cleanId(providerId, MAX_FOLDER);
    if (!acct || !fold) return false;
    return normalize(list).some((item) => sameTarget(item, acct, fold, prov));
  }

  function pin(list, entry) {
    const item = normalizeItem(entry);
    const current = normalize(list);
    if (!item) return current;
    const idx = current.findIndex((row) => sameTarget(row, item.accountId, item.folderId, item.providerId || ""));
    if (idx >= 0) {
      const row = current[idx];
      const shouldBackfillProvider = !row.providerId && !!item.providerId;
      const shouldRefreshFolder = !!(item.providerId && row.providerId === item.providerId && row.folderId !== item.folderId);
      if (!shouldBackfillProvider && !shouldRefreshFolder) return current;
      const next = current.slice();
      next[idx] = {
        accountId: row.accountId,
        folderId: shouldRefreshFolder ? item.folderId : row.folderId,
        providerId: row.providerId || item.providerId,
      };
      return normalize(next);
    }
    if (current.length >= MAX_FAVORITES) return current;
    return current.concat([item]);
  }

  function unpin(list, accountId, folderId, providerId = "") {
    const acct = cleanId(accountId, MAX_ACCOUNT);
    const fold = cleanId(folderId, MAX_FOLDER);
    const prov = cleanId(providerId, MAX_FOLDER);
    if (!acct || !fold) return normalize(list);
    return normalize(list).filter((item) => !sameTarget(item, acct, fold, prov));
  }

  function move(list, index, delta) {
    const current = normalize(list);
    if (!Number.isInteger(index) || !Number.isInteger(delta)) return current;
    const target = index + delta;
    if (index < 0 || index >= current.length || target < 0 || target >= current.length || target === index) {
      return current;
    }
    const next = current.slice();
    const [item] = next.splice(index, 1);
    next.splice(target, 0, item);
    return next;
  }

  function findFolderInAccount(folders, folderId, providerId, isVirtual) {
    const list = Array.isArray(folders) ? folders : [];
    const real = list.filter((folder) => folder && folderIdOf(folder) && (!isVirtual || !isVirtual(folder)));
    const exact = real.find((folder) => folderIdOf(folder) === folderId);
    if (exact) return exact;
    if (!providerId) return null;
    const byProvider = real.filter((folder) => providerIdOf(folder) === providerId);
    return byProvider.length === 1 ? byProvider[0] : null;
  }

  function defaultMailboxName(account) {
    if (!account) return "";
    if (account.isLocal) return firstText(account.label, account.name, "Local Folders");
    return firstText(account.label, account.email, account.displayEmail, account.name, accountIdOf(account), account.id);
  }

  function defaultFullMailboxName(account) {
    if (!account) return "";
    if (account.isLocal) return firstText(account.label, account.name, "Local Folders");
    const email = firstText(account.email, account.displayEmail);
    const name = firstText(account.label, account.name);
    if (name && email && name !== email) return name + " · " + email;
    return email || name || firstText(accountIdOf(account), account.id);
  }

  function resolve(list, entries, options = {}) {
    const pins = normalize(list);
    if (!pins.length) return [];
    const isVirtual = typeof options.isVirtual === "function" ? options.isVirtual : (folder) => folder?.type === "virtual";
    const labelForFolder = typeof options.labelForFolder === "function"
      ? options.labelForFolder
      : (folder) => firstText(folder?.label, folder?.name, folderIdOf(folder), folder?.id);
    const mailboxNameFor = typeof options.mailboxNameFor === "function" ? options.mailboxNameFor : defaultMailboxName;
    const fullMailboxNameFor = typeof options.fullMailboxNameFor === "function" ? options.fullMailboxNameFor : defaultFullMailboxName;

    const byAccount = new Map();
    for (const entry of Array.isArray(entries) ? entries : []) {
      const id = accountIdOf(entry?.account);
      if (id && !byAccount.has(id)) byAccount.set(id, entry);
    }

    const preliminary = pins.map((pinItem, index) => {
      const accountEntry = byAccount.get(pinItem.accountId) || null;
      const account = accountEntry ? accountEntry.account : null;
      const matched = accountEntry
        ? findFolderInAccount(accountEntry.folders, pinItem.folderId, pinItem.providerId || "", isVirtual)
        : null;
      const available = !!(account && matched);
      const matchedFolderId = matched ? folderIdOf(matched) : "";
      const matchedProviderId = matched ? providerIdOf(matched) : "";
      const label = available
        ? firstText(labelForFolder(matched, account), matched.name, matchedFolderId, matched.id)
        : "Unavailable folder";
      const mailboxLabel = account
        ? firstText(mailboxNameFor(account), accountIdOf(account), account.id)
        : "Unavailable mailbox";
      const fullMailboxLabel = account
        ? firstText(fullMailboxNameFor(account), mailboxLabel, accountIdOf(account), account.id)
        : pinItem.accountId;
      const rawCount = matched ? Number(matched.unreadCount) : 0;
      const unreadCount = Number.isFinite(rawCount) && rawCount > 0 ? Math.floor(rawCount) : 0;
      return {
        index,
        accountId: pinItem.accountId,
        folderId: matched ? matchedFolderId : pinItem.folderId,
        storedFolderId: pinItem.folderId,
        providerId: matchedProviderId || (pinItem.providerId || ""),
        available,
        accountMissing: !account,
        account,
        folder: matched,
        label,
        rawName: matched ? firstText(matched.name, matchedFolderId, matched.id) : "",
        mailboxLabel,
        fullMailboxLabel,
        unreadCount,
        wellKnownName: matched ? String(matched.wellKnownName || matched.wellKnown || "") : "",
      };
    });

    const labelCounts = new Map();
    for (const row of preliminary) {
      if (!row.available) continue;
      const key = row.label.trim().toLowerCase();
      labelCounts.set(key, (labelCounts.get(key) || 0) + 1);
    }

    const mailboxCountsForLabel = new Map();
    for (const row of preliminary) {
      if (!row.available) continue;
      const key = row.label.trim().toLowerCase();
      if ((labelCounts.get(key) || 0) < 2) continue;
      const boxKey = key + "\0" + row.mailboxLabel.trim().toLowerCase();
      mailboxCountsForLabel.set(boxKey, (mailboxCountsForLabel.get(boxKey) || 0) + 1);
    }

    return preliminary.map((row) => {
      const key = row.label.trim().toLowerCase();
      const duplicate = row.available && (labelCounts.get(key) || 0) > 1;
      const boxKey = key + "\0" + row.mailboxLabel.trim().toLowerCase();
      const needsFullMailbox = duplicate && (mailboxCountsForLabel.get(boxKey) || 0) > 1;
      return {
        ...row,
        showMailbox: !row.available || duplicate,
        mailboxBadge: needsFullMailbox ? row.fullMailboxLabel : row.mailboxLabel,
      };
    });
  }

  return {
    STORAGE_KEY,
    COLLAPSED_KEY,
    MAX_FAVORITES,
    normalize,
    read,
    write,
    readCollapsed,
    writeCollapsed,
    isPinned,
    pin,
    unpin,
    move,
    resolve,
  };
});
