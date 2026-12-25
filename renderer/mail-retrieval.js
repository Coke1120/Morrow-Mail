"use strict";

(function () {
  const key = "morrow.saved-searches.v1";
  const date = value => typeof value === "string" && /^\d{4}-\d{2}-\d{2}$/.test(value) ? value : "";
  const string = (value, max) => typeof value === "string" ? value.trim().slice(0, max) : "";
  function normalize(value) {
    if (!Array.isArray(value)) return [];
    return value.slice(0, 200).flatMap(item => {
      const id = string(item?.id, 80);
      const name = string(item?.name, 80);
      const accountId = string(item?.accountId, 512);
      const query = string(item?.query, 4096);
      const dateFrom = date(item?.dateFrom);
      const dateThrough = date(item?.dateThrough);
      const folderId = item?.folderId ?? "";
      if (!id || !name || !accountId || !query || typeof folderId !== "string" || folderId.length > 4096
          || (dateFrom && dateThrough && dateFrom > dateThrough)) return [];
      return [{ id, name, accountId, folderId, query, dateFrom, dateThrough, toMeOnly: item.toMeOnly === true }];
    }).filter((item, index, items) => items.findIndex(entry => entry.id === item.id) === index);
  }
  function read() {
    try { return normalize(JSON.parse(localStorage.getItem(key))); } catch { return []; }
  }
  function write(entries) {
    try { localStorage.setItem(key, JSON.stringify(normalize(entries))); } catch { /* Optional convenience. */ }
  }
  function clearAccount(accountId) {
    const current = read();
    if (!accountId) return current;
    const next = current.filter(entry => entry.accountId !== accountId);
    if (next.length !== current.length) write(next);
    return next;
  }
  window.morrowMailRetrieval = { read, write, clearAccount };
})();
