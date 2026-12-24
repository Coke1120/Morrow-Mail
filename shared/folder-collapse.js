(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowFolderCollapse = api;
})(typeof window === "object" ? window : globalThis, function () {
  const MAX_ACCOUNTS = 80;
  const MAX_IDS = 300;
  const MAX_ACCOUNT = 200;
  const MAX_FOLDER = 500;
  // sidebarCollapsedFolders["*"] holds "all-account-mail" when that section is collapsed.
  const ALL_ACCOUNT_MAIL_ACCOUNT = "*";
  const ALL_ACCOUNT_MAIL_ID = "all-account-mail";

  function cleanId(value, max) {
    if (typeof value !== "string") return "";
    const id = value.trim();
    if (!id || id.length > max) return "";
    if (id === "__proto__" || id === "constructor" || id === "prototype") return "";
    return id;
  }

  function rowId(raw, max) {
    return raw == null ? "" : cleanId(String(raw), max);
  }

  function normalize(value) {
    const out = {};
    if (!value || typeof value !== "object" || Array.isArray(value)) return out;
    const accounts = [];
    const seenAccounts = new Set();
    for (const key of Object.keys(value)) {
      const accountId = cleanId(key, MAX_ACCOUNT);
      if (!accountId || seenAccounts.has(accountId)) continue;
      seenAccounts.add(accountId);
      accounts.push(accountId);
    }
    for (const accountId of accounts.slice(-MAX_ACCOUNTS)) {
      const raw = value[accountId];
      if (!Array.isArray(raw)) continue;
      const ids = [];
      const seen = new Set();
      for (const item of raw) {
        const id = cleanId(item, MAX_FOLDER);
        if (!id || seen.has(id)) continue;
        seen.add(id);
        ids.push(id);
      }
      if (ids.length) out[accountId] = ids.slice(-MAX_IDS);
    }
    return out;
  }

  function cast(value) {
    if (!value || typeof value !== "object" || Array.isArray(value)) {
      throw new Error("Collapsed folders must be an object of folder ids.");
    }
    return normalize(value);
  }

  // Explicit per-mailbox choices override the legacy provider defaults.
  function normalizeAccountExpanded(value) {
    const out = {};
    if (!value || typeof value !== "object" || Array.isArray(value)) return out;
    for (const key of Object.keys(value).slice(-MAX_ACCOUNTS)) {
      const id = cleanId(key, MAX_ACCOUNT);
      if (id && typeof value[key] === "boolean") out[id] = value[key];
    }
    return out;
  }

  function setAccountExpanded(store, change) {
    const id = change && cleanId(change.accountId, MAX_ACCOUNT);
    if (!id || typeof change.expanded !== "boolean") {
      throw new Error("Account expansion requires a mailbox id and an expanded boolean.");
    }
    return normalizeAccountExpanded(Object.assign(normalizeAccountExpanded(store), { [id]: change.expanded }));
  }

  function idsFor(store, accountId) {
    const map = normalize(store);
    const id = cleanId(String(accountId || ""), MAX_ACCOUNT);
    return id && map[id] ? map[id].slice() : [];
  }

  function allAccountMailCollapsed(store) {
    return idsFor(store, ALL_ACCOUNT_MAIL_ACCOUNT).indexOf(ALL_ACCOUNT_MAIL_ID) >= 0;
  }

  function toggle(store, accountId, folderId) {
    const map = normalize(store);
    const account = cleanId(String(accountId || ""), MAX_ACCOUNT);
    const folder = cleanId(String(folderId || ""), MAX_FOLDER);
    if (!account || !folder) return map;
    const list = map[account] ? map[account].slice() : [];
    const index = list.indexOf(folder);
    if (index >= 0) list.splice(index, 1);
    else list.push(folder);
    if (list.length) map[account] = list.slice(-MAX_IDS);
    else delete map[account];
    return map;
  }

  function collapseIds(store, accountId, folderIds) {
    const map = normalize(store);
    const account = cleanId(String(accountId || ""), MAX_ACCOUNT);
    if (!account) return map;
    const list = map[account] ? map[account].slice() : [];
    const seen = new Set(list);
    const incoming = Array.isArray(folderIds) ? folderIds : [];
    for (const item of incoming) {
      const id = cleanId(String(item || ""), MAX_FOLDER);
      if (!id || seen.has(id)) continue;
      seen.add(id);
      list.push(id);
    }
    if (list.length) map[account] = list.slice(-MAX_IDS);
    else delete map[account];
    return map;
  }

  function folderTreeKey(rows, index, key) {
    const list = Array.isArray(rows) ? rows : [];
    const at = Number.isInteger(index) ? index : -1;
    if (key !== "ArrowUp" && key !== "ArrowDown" && key !== "ArrowLeft" && key !== "ArrowRight") {
      return { type: "none" };
    }
    if (key === "ArrowUp" || key === "ArrowDown") {
      if (!list.length) return { type: "none" };
      const delta = key === "ArrowDown" ? 1 : -1;
      const next = at < 0 ? (delta > 0 ? 0 : list.length - 1) : at + delta;
      if (next < 0 || next >= list.length) return { type: "none" };
      return { type: "move", index: next };
    }
    if (at < 0 || at >= list.length || !list[at]) return { type: "none" };
    const row = list[at];
    const hasChild = row.hasChild === true;
    const expanded = hasChild && row.expanded === true;
    const collapsible = row.collapsible !== false;
    const id = rowId(row.id, MAX_FOLDER);
    const outId = id || (row.id != null ? String(row.id) : "");
    if (key === "ArrowLeft") {
      if (expanded && collapsible) return { type: "collapse", index: at, id: outId };
      const parentId = rowId(row.parentId, MAX_FOLDER);
      if (parentId && parentId !== id) {
        for (let i = 0; i < list.length; i += 1) {
          if (i !== at && list[i] && rowId(list[i].id, MAX_FOLDER) === parentId) return { type: "move", index: i };
        }
      }
      return { type: "parent", index: at, id: outId };
    }
    if (hasChild && !expanded && collapsible) return { type: "expand", index: at, id: outId };
    if (expanded) {
      if (id) {
        for (let i = at + 1; i < list.length; i += 1) {
          if (list[i] && rowId(list[i].parentId, MAX_FOLDER) === id && rowId(list[i].id, MAX_FOLDER) !== id) {
            return { type: "move", index: i };
          }
        }
        for (let i = 0; i < at; i += 1) {
          if (list[i] && rowId(list[i].parentId, MAX_FOLDER) === id && rowId(list[i].id, MAX_FOLDER) !== id) {
            return { type: "move", index: i };
          }
        }
      }
      return { type: "child", index: at, id: outId };
    }
    return { type: "none" };
  }

  function visibleRows(tree, store, accountId) {
    const list = Array.isArray(tree) ? tree : [];
    const collapsed = new Set(idsFor(store, accountId));
    const parentById = new Map();
    const expandedById = new Map();
    const validIds = [];
    for (const folder of list) {
      if (!folder) continue;
      const id = rowId(folder.id, MAX_FOLDER);
      if (!id) continue;
      if (!parentById.has(id)) {
        const rawParent = rowId(folder.parentId, MAX_FOLDER);
        parentById.set(id, rawParent && rawParent !== id ? rawParent : "");
        expandedById.set(id, folder.collapsible === false || !collapsed.has(id));
        validIds.push(id);
      }
    }
    const parents = new Set();
    for (const id of validIds) {
      const p = parentById.get(id);
      if (!p || p === id) continue;
      const seen = new Set([id]);
      let anc = p;
      let cyclic = false;
      while (anc) {
        if (anc === id) {
          cyclic = true;
          break;
        }
        if (seen.has(anc)) break;
        seen.add(anc);
        anc = parentById.get(anc) || "";
      }
      if (cyclic) {
        parentById.set(id, "");
      } else {
        parents.add(p);
      }
    }
    const out = [];
    for (const folder of list) {
      if (!folder) continue;
      const id = rowId(folder.id, MAX_FOLDER);
      if (!id) continue;
      let anc = parentById.get(id) || "";
      let isHidden = false;
      const seen = new Set([id]);
      while (anc) {
        if (seen.has(anc)) break;
        seen.add(anc);
        if (expandedById.has(anc) && expandedById.get(anc) === false) {
          isHidden = true;
          break;
        }
        anc = parentById.get(anc) || "";
      }
      if (isHidden) continue;
      const hasChild = parents.has(id);
      const expanded = folder.collapsible === false || !collapsed.has(id);
      out.push(Object.assign({}, folder, { hasChild: hasChild, expanded: expanded }));
    }
    return out;
  }

  return {
    ALL_ACCOUNT_MAIL_ACCOUNT: ALL_ACCOUNT_MAIL_ACCOUNT,
    ALL_ACCOUNT_MAIL_ID: ALL_ACCOUNT_MAIL_ID,
    normalize: normalize,
    normalizeAccountExpanded: normalizeAccountExpanded,
    setAccountExpanded: setAccountExpanded,
    cast: cast,
    idsFor: idsFor,
    allAccountMailCollapsed: allAccountMailCollapsed,
    toggle: toggle,
    collapseIds: collapseIds,
    folderTreeKey: folderTreeKey,
    visibleRows: visibleRows,
  };
});
