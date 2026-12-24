// Previous-mail-from-sender parsing, query text, and page merge. No I/O and no Electron.
(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowSenderHistory = api;
})(typeof window === "object" ? window : globalThis, function () {
  const SENDER_PAGE_SIZE = 50;
  const LOCAL_PART = /^[A-Z0-9._%+-]+$/i;
  const RAW_DOMAIN = /^[a-z0-9.\-\u0080-\u{10ffff}]+$/iu;
  const DNS_LABEL = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
  const TLD_LABEL = /^(?:[a-z]{2,}|xn--[a-z0-9-]{2,})$/;
  const UNQUOTED_BARE_EMAIL = /(?:^|\s)[^\s<>@,;:"\\()]+@[^\s<>@,;:"\\()]+\.[^\s<>@,;:"\\()]+(?:\s|$)/;

  function normalizeAddrSpec(value) {
    const text = String(value == null ? "" : value).trim();
    if (!text || text.length > 254) return "";
    const at = text.indexOf("@");
    if (at <= 0 || at !== text.lastIndexOf("@")) return "";
    const local = text.slice(0, at);
    const rawDomain = text.slice(at + 1);
    if (!local || local.length > 64 || !LOCAL_PART.test(local)) return "";
    if (!rawDomain || rawDomain.startsWith(".") || rawDomain.endsWith(".") || rawDomain.includes("..") || !RAW_DOMAIN.test(rawDomain)) {
      return "";
    }
    let domain = rawDomain.toLowerCase();
    if (/[^\x00-\x7f]/.test(rawDomain)) {
      try {
        domain = new URL("https://" + rawDomain).hostname.toLowerCase();
      } catch {
        return "";
      }
    }
    if (!domain || domain.length > 253) return "";
    const labels = domain.split(".");
    if (labels.length < 2) return "";
    for (const label of labels) {
      if (!DNS_LABEL.test(label)) return "";
    }
    if (!TLD_LABEL.test(labels[labels.length - 1])) return "";
    const normalized = local.toLowerCase() + "@" + domain;
    return normalized.length <= 254 ? normalized : "";
  }

  function isAddrSpec(value) {
    return Boolean(normalizeAddrSpec(value));
  }

  function hasUnquotedBareEmail(rawPrefix) {
    let out = "";
    let quote = false;
    let angle = false;
    for (let i = 0; i < rawPrefix.length; i += 1) {
      const ch = rawPrefix[i];
      if (quote) {
        if (ch === "\\" && i + 1 < rawPrefix.length) i += 1;
        else if (ch === '"') { quote = false; out += " "; }
        continue;
      }
      if (angle) {
        if (ch === ">") { angle = false; out += " "; }
        continue;
      }
      if (ch === '"') { quote = true; out += " "; continue; }
      if (ch === "<") { angle = true; out += " "; continue; }
      out += ch;
    }
    return UNQUOTED_BARE_EMAIL.test(out);
  }

  function splitSenderEntries(header) {
    const text = String(header == null ? "" : header);
    const entries = [];
    let start = 0;
    let quote = false;
    let commentDepth = 0;
    let angle = false;
    for (let i = 0; i < text.length; i += 1) {
      const ch = text[i];
      if (quote) {
        if (ch === "\\") { i += 1; continue; }
        if (ch === '"') quote = false;
        continue;
      }
      if (commentDepth > 0) {
        if (ch === "\\") { i += 1; continue; }
        if (ch === "(") commentDepth += 1;
        else if (ch === ")") commentDepth -= 1;
        continue;
      }
      if (ch === '"') { quote = true; continue; }
      if (ch === "(" && !angle) { commentDepth = 1; continue; }
      if (ch === "<") { angle = true; continue; }
      if (ch === ">") { if (angle) angle = false; continue; }
      if (!angle && ch === ",") {
        const piece = text.slice(start, i).trim();
        if (piece) entries.push(piece);
        start = i + 1;
      }
    }
    const tail = text.slice(start).trim();
    if (tail) entries.push(tail);
    return entries;
  }

  function stripSenderComments(entry) {
    let out = "";
    let quote = false;
    let commentDepth = 0;
    for (let i = 0; i < entry.length; i += 1) {
      const ch = entry[i];
      if (quote) {
        out += ch;
        if (ch === "\\" && i + 1 < entry.length) {
          i += 1;
          out += entry[i];
        } else if (ch === '"') {
          quote = false;
        }
        continue;
      }
      if (commentDepth > 0) {
        if (ch === "\\") { i += 1; continue; }
        if (ch === "(") commentDepth += 1;
        else if (ch === ")") {
          commentDepth -= 1;
          if (commentDepth === 0) out += " ";
        }
        continue;
      }
      if (ch === '"') { quote = true; out += ch; continue; }
      if (ch === "(") { commentDepth = 1; continue; }
      out += ch;
    }
    return out.trim();
  }

  function cleanSenderDisplayName(raw) {
    const trimmed = String(raw == null ? "" : raw).trim();
    if (!trimmed) return "";
    if (/^"(?:[^"\\]|\\.)*"$/.test(trimmed)) {
      return trimmed.slice(1, -1).replace(/\\(.)/g, "$1").trim();
    }
    return trimmed.replace(/^"(.*)"$/, "$1").replace(/"/g, "").trim();
  }

  function parseSenderEntry(entry) {
    const text = String(entry == null ? "" : entry).trim();
    if (!text) return null;
    let quote = false;
    let commentDepth = 0;
    let inAngle = false;
    let angleStart = -1;
    let lastAngle = null;
    let hasTrailingBody = false;
    for (let i = 0; i < text.length; i += 1) {
      const ch = text[i];
      if (quote) {
        if (ch === "\\") {
          if (i + 1 >= text.length) return null;
          i += 1;
          continue;
        }
        if (ch === '"') quote = false;
        continue;
      }
      if (commentDepth > 0) {
        if (ch === "\\") {
          if (i + 1 >= text.length) return null;
          i += 1;
          continue;
        }
        if (ch === "(") commentDepth += 1;
        else if (ch === ")") commentDepth -= 1;
        continue;
      }
      if (inAngle) {
        if (ch === "<") return null;
        if (ch === ">") {
          lastAngle = { start: angleStart, inner: text.slice(angleStart + 1, i) };
          inAngle = false;
          hasTrailingBody = false;
        }
        continue;
      }
      if (ch === '"') {
        quote = true;
        if (lastAngle) hasTrailingBody = true;
        continue;
      }
      if (ch === "(") { commentDepth = 1; continue; }
      if (ch === "<") {
        inAngle = true;
        angleStart = i;
        continue;
      }
      if (lastAngle && !/\s/.test(ch)) {
        hasTrailingBody = true;
      }
    }
    if (quote || commentDepth > 0 || inAngle) return null;
    if (lastAngle) {
      if (hasTrailingBody) return null;
      const address = lastAngle.inner.trim();
      if (!isAddrSpec(address)) return null;
      const rawPrefix = lastAngle.start > 0 ? text.slice(0, lastAngle.start) : "";
      const displayName = rawPrefix && !hasUnquotedBareEmail(rawPrefix) ? cleanSenderDisplayName(rawPrefix) : "";
      return { address: address, displayName: displayName };
    }
    const bare = stripSenderComments(text);
    if (!isAddrSpec(bare)) return null;
    return { address: bare, displayName: "" };
  }

  function parseSenderMailboxes(header) {
    const mailboxes = [];
    for (const entry of splitSenderEntries(header)) {
      const parsed = parseSenderEntry(entry);
      if (parsed) mailboxes.push(parsed);
    }
    return mailboxes;
  }

  function parseSenderAddresses(header) {
    const kept = [];
    for (const mailbox of parseSenderMailboxes(header)) {
      if (kept.indexOf(mailbox.address) >= 0) continue;
      kept.push(mailbox.address);
    }
    return kept;
  }

  function senderHeader(header) {
    const mailboxes = parseSenderMailboxes(header);
    if (!mailboxes.length) return { address: "", displayName: "", addresses: [] };
    const addresses = [];
    for (const mailbox of mailboxes) {
      if (addresses.indexOf(mailbox.address) >= 0) continue;
      addresses.push(mailbox.address);
    }
    return { address: mailboxes[0].address, displayName: mailboxes[0].displayName, addresses: addresses };
  }

  function canonicalAddress(address) {
    return String(address == null ? "" : address).trim().toLowerCase();
  }

  function queryAddress(address) {
    return normalizeAddrSpec(address);
  }

  function gmailFromQuery(address) {
    const addr = queryAddress(address);
    return addr ? `from:"${addr}"` : "";
  }

  function graphFromFilter(address) {
    const addr = queryAddress(address);
    return addr ? `from/emailAddress/address eq '${addr}'` : "";
  }

  function imapFromNeedle(address) {
    const addr = queryAddress(address);
    return addr ? `from:${addr}` : "";
  }

  function headerMatches(header, address) {
    const want = queryAddress(address);
    if (!want) return false;
    return parseSenderAddresses(header).some((item) => queryAddress(item) === want);
  }

  function normalizeMessageId(value) {
    let text = String(value == null ? "" : value).trim();
    if (text.startsWith("<") && text.endsWith(">") && text.length >= 2) text = text.slice(1, -1).trim();
    return text.toLowerCase();
  }

  function sortStamp(row) {
    if (row && Number.isFinite(row.listSortTs)) return row.listSortTs;
    const parsed = Date.parse(row && row.date);
    return Number.isFinite(parsed) ? parsed : null;
  }

  function compareRows(a, b, prefer) {
    const ta = sortStamp(a);
    const tb = sortStamp(b);
    if (ta == null && tb != null) return 1;
    if (tb == null && ta != null) return -1;
    if (ta != null && tb != null && ta !== tb) return tb - ta;
    const preferRank = (row) => (row.accountId === prefer ? 0 : 1);
    const preferDelta = preferRank(a) - preferRank(b);
    if (preferDelta) return preferDelta;
    const orderDelta = (Number(a.order) || 0) - (Number(b.order) || 0);
    if (orderDelta) return orderDelta;
    return String(a.id).localeCompare(String(b.id));
  }

  function publicRow(row) {
    return {
      id: row.id,
      accountId: row.accountId,
      subject: row.subject || "",
      date: row.date || "",
      listSortTs: Number.isFinite(row.listSortTs) ? row.listSortTs : null,
      unread: !!row.unread,
      messageId: row.messageId || "",
      current: row.current === true,
    };
  }

  function scopedRowKey(accountId, rowId) {
    return String(accountId == null ? "" : accountId) + "\0" + String(rowId == null ? "" : rowId);
  }

  function pageSenderHistory(input) {
    const opts = input || {};
    const accounts = (Array.isArray(opts.accounts) ? opts.accounts : []).slice();
    accounts.sort((a, b) => (Number(a && a.order) || 0) - (Number(b && b.order) || 0));
    const prefer = String(opts.preferAccountId || "");
    const currentId = String(opts.currentId || "");
    const currentAccountId = opts.currentAccountId != null ? String(opts.currentAccountId) : "";
    const currentRfc = normalizeMessageId(opts.currentMessageId);
    const resume = opts.resume && typeof opts.resume === "object" && !Array.isArray(opts.resume) ? opts.resume : {};
    const hasSeenScoped = Array.isArray(resume.seenScopedIds);
    const seenScopedIds = new Set(hasSeenScoped ? resume.seenScopedIds.map((id) => String(id)) : []);
    const seenIds = new Set(Array.isArray(resume.seenIds) ? resume.seenIds.map((id) => String(id)) : []);
    const seenRfc = new Set(Array.isArray(resume.seenRfc) ? resume.seenRfc.map((id) => String(id)) : []);
    const buffers = resume.buffers && typeof resume.buffers === "object" ? resume.buffers : {};
    const resumeCursors = resume.cursors && typeof resume.cursors === "object" ? resume.cursors : {};
    const resumeExhausted = resume.exhausted && typeof resume.exhausted === "object" ? resume.exhausted : {};
    const resumeStatuses = resume.statuses && typeof resume.statuses === "object" ? resume.statuses : {};
    const presentAccounts = new Set(accounts.map((account) => String(account && account.accountId || "")));
    let carryIdx = 0;
    for (const bufAccountId of Object.keys(buffers)) {
      if (!bufAccountId || presentAccounts.has(bufAccountId)) continue;
      const list = buffers[bufAccountId];
      if (!Array.isArray(list) || !list.length) continue;
      const bufferedOrder = list.find((row) => row && Number.isFinite(row.order));
      const prevStatus = resumeStatuses[bufAccountId] && typeof resumeStatuses[bufAccountId] === "object" ? resumeStatuses[bufAccountId] : {};
      accounts.push({
        accountId: bufAccountId,
        order: bufferedOrder ? bufferedOrder.order : accounts.length + carryIdx,
        hits: [],
        exhausted: Object.prototype.hasOwnProperty.call(resumeExhausted, bufAccountId) ? resumeExhausted[bufAccountId] === true : true,
        cursor: Object.prototype.hasOwnProperty.call(resumeCursors, bufAccountId) ? resumeCursors[bufAccountId] : null,
        status: prevStatus.status || "ok",
        message: prevStatus.message || "",
      });
      presentAccounts.add(bufAccountId);
      carryIdx += 1;
    }
    accounts.sort((a, b) => (Number(a && a.order) || 0) - (Number(b && b.order) || 0));
    const bufferIds = new Set();
    for (const bufAccountId of Object.keys(buffers)) {
      const list = buffers[bufAccountId];
      if (!Array.isArray(list)) continue;
      for (const row of list) {
        if (row && row.id != null) {
          const rowAccountId = row.accountId != null && row.accountId !== "" ? String(row.accountId) : bufAccountId;
          bufferIds.add(scopedRowKey(rowAccountId, row.id));
        }
      }
    }

    const pooled = [];
    const pooledIds = new Set();
    for (const account of accounts) {
      const accountId = String(account && account.accountId || "");
      const order = Number.isFinite(account && account.order) ? account.order : 0;
      const buffered = Array.isArray(buffers[accountId]) ? buffers[accountId] : [];
      const hits = Array.isArray(account && account.hits) ? account.hits : [];
      for (const hit of buffered.concat(hits)) {
        if (!hit || hit.id == null || hit.id === "") continue;
        const rowId = String(hit.id);
        const scopedKey = scopedRowKey(accountId, rowId);
        const alreadySeen = hasSeenScoped ? seenScopedIds.has(scopedKey) : seenIds.has(rowId);
        if (alreadySeen || pooledIds.has(scopedKey)) continue;
        const rfc = normalizeMessageId(hit.messageId);
        if (rfc && seenRfc.has(rfc) && !bufferIds.has(scopedKey)) continue;
        pooledIds.add(scopedKey);
        pooled.push({
          id: rowId,
          accountId: accountId,
          subject: hit.subject || "",
          date: hit.date || "",
          listSortTs: hit.listSortTs,
          unread: !!hit.unread,
          messageId: hit.messageId || "",
          order: order,
        });
      }
    }

    const groups = new Map();
    const survivors = [];
    for (const row of pooled) {
      const rfc = normalizeMessageId(row.messageId);
      if (!rfc) {
        survivors.push(row);
        continue;
      }
      if (!groups.has(rfc)) groups.set(rfc, []);
      groups.get(rfc).push(row);
    }
    for (const [rfc, rows] of groups) {
      let winner = null;
      for (const row of rows) {
        if (row.accountId === prefer) {
          winner = row;
          break;
        }
      }
      if (!winner) {
        winner = rows.slice().sort((a, b) => a.order - b.order || String(a.id).localeCompare(String(b.id)) || String(a.accountId).localeCompare(String(b.accountId)))[0];
      }
      const winnerKey = scopedRowKey(winner.accountId, winner.id);
      winner.losers = rows.filter((row) => scopedRowKey(row.accountId, row.id) !== winnerKey);
      survivors.push(winner);
    }

    survivors.sort((a, b) => compareRows(a, b, prefer));
    const page = survivors.slice(0, SENDER_PAGE_SIZE);
    const rest = survivors.slice(SENDER_PAGE_SIZE);
    const markCurrent = (row) => {
      const rfc = normalizeMessageId(row.messageId);
      const idMatches = !!currentId && row.id === currentId && (!currentAccountId || row.accountId === currentAccountId);
      row.current = idMatches || (!!currentRfc && rfc === currentRfc);
    };
    for (const row of page) {
      markCurrent(row);
      seenIds.add(row.id);
      seenScopedIds.add(scopedRowKey(row.accountId, row.id));
      const rfc = normalizeMessageId(row.messageId);
      if (rfc) seenRfc.add(rfc);
      if (Array.isArray(row.losers)) {
        for (const loser of row.losers) {
          seenIds.add(loser.id);
          seenScopedIds.add(scopedRowKey(loser.accountId, loser.id));
        }
      }
    }

    const nextBuffers = {};
    const pushBufferRow = (row) => {
      markCurrent(row);
      if (!nextBuffers[row.accountId]) nextBuffers[row.accountId] = [];
      nextBuffers[row.accountId].push(publicRow(row));
    };
    for (const row of rest) {
      pushBufferRow(row);
      if (Array.isArray(row.losers)) {
        for (const loser of row.losers) pushBufferRow(loser);
      }
    }

    const cursors = {};
    const exhaustedMap = {};
    const statuses = {};
    let allExhausted = accounts.length > 0;
    for (const account of accounts) {
      const accountId = String(account && account.accountId || "");
      cursors[accountId] = account && account.cursor ? account.cursor : null;
      exhaustedMap[accountId] = !!(account && account.exhausted === true);
      statuses[accountId] = {
        status: (account && account.status) || "ok",
        message: (account && account.message) || "",
      };
      if (!(account && account.exhausted === true)) allExhausted = false;
    }
    if (!accounts.length) allExhausted = true;
    if (rest.length) allExhausted = false;

    return {
      rows: page.map(publicRow),
      resume: {
        buffers: nextBuffers,
        seenIds: Array.from(seenIds),
        seenScopedIds: Array.from(seenScopedIds),
        seenRfc: Array.from(seenRfc),
        cursors: cursors,
        exhausted: exhaustedMap,
        statuses: statuses,
      },
      exhausted: allExhausted && rest.length === 0,
      accounts: accounts.map((account) => ({
        accountId: String(account && account.accountId || ""),
        email: (account && account.email) || "",
        label: account && account.label != null ? account.label : "",
        name: account && account.name != null ? account.name : "",
        status: (account && account.status) || "ok",
        message: (account && account.message) || "",
      })),
    };
  }

  return {
    SENDER_PAGE_SIZE: SENDER_PAGE_SIZE,
    isAddrSpec: isAddrSpec,
    parseSenderAddresses: parseSenderAddresses,
    senderHeader: senderHeader,
    canonicalAddress: canonicalAddress,
    gmailFromQuery: gmailFromQuery,
    graphFromFilter: graphFromFilter,
    imapFromNeedle: imapFromNeedle,
    headerMatches: headerMatches,
    normalizeMessageId: normalizeMessageId,
    pageSenderHistory: pageSenderHistory,
  };
});
