"use strict";

const mailTriage = (() => {
  const unreadKey = "morrow.keepInboxUnread";
  const recentKey = (accountId, kind) => "morrow.recentMove:" + JSON.stringify([accountId, kind]);

  function keepInboxUnread() {
    try { return localStorage.getItem(unreadKey) === "1"; }
    catch { return false; }
  }

  function setKeepInboxUnread(enabled) {
    try { localStorage.setItem(unreadKey, enabled ? "1" : "0"); } catch { /* Optional convenience. */ }
  }

  function clearAccount(accountId) {
    if (!accountId) return;
    try {
      const prefix = "morrow.recentMove:";
      const toRemove = [];
      for (let i = 0; i < localStorage.length; i += 1) {
        const key = localStorage.key(i);
        if (!key || !key.startsWith(prefix)) continue;
        try {
          const parsed = JSON.parse(key.slice(prefix.length));
          if (Array.isArray(parsed) && parsed[0] === accountId) toRemove.push(key);
        } catch { /* ignore malformed key */ }
      }
      for (const key of toRemove) localStorage.removeItem(key);
    } catch { /* Optional convenience. */ }
  }

  function recentMoves(accountId, kind) {
    try {
      const ids = JSON.parse(localStorage.getItem(recentKey(accountId, kind)));
      return Array.isArray(ids) ? [...new Set(ids.filter(id => typeof id === "string" && id))].slice(0, 5) : [];
    } catch { return []; }
  }

  function rememberMove(accountId, kind, id) {
    if (!accountId || typeof id !== "string" || !id) return;
    const ids = [id, ...recentMoves(accountId, kind).filter(recent => recent !== id)].slice(0, 5);
    try { localStorage.setItem(recentKey(accountId, kind), JSON.stringify(ids)); } catch { /* Optional convenience. */ }
  }

  function writableFolder(folder) {
    return !!folder && folder.selectable !== false && folder.enabled !== false
      && !folder.readOnly && !folder.readonly && !folder.noSelect && !folder.NoSelect && !folder.noselect
      && ![folder.flags, folder.attributes].flat().some(flag => String(flag).toLowerCase() === "\\noselect");
  }

  return { keepInboxUnread, setKeepInboxUnread, recentMoves, rememberMove, clearAccount, writableFolder };
})();
