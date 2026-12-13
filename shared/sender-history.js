// Previous-mail-from-sender parsing, query text, and page merge. No I/O and no Electron.
(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowSenderHistory = api;
})(typeof window === "object" ? window : globalThis, function () {
  const SENDER_PAGE_SIZE = 50;
  const ADDR_SPEC = /^[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}$/i;

  function isAddrSpec(value) {
    const text = String(value == null ? "" : value).trim();
    if (!text || text.length > 254) return false;
    return ADDR_SPEC.test(text);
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
      return trimmed.slice(1, -1).replace(/\\(.)/g, "$1").replace(/"/g, "").trim();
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
      const displayName = lastAngle.start > 0 ? cleanSenderDisplayName(text.slice(0, lastAngle.start)) : "";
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
    const addr = canonicalAddress(address);
    return isAddrSpec(addr) ? addr : "";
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
    return parseSenderAddresses(header).some((item) => item.toLowerCase() === want);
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

  function pageSenderHistory(input) {
    const opts = input || {};
    const accounts = (Array.isArray(opts.accounts) ? opts.accounts : []).slice();
    accounts.sort((a, b) => (Number(a && a.order) || 0) - (Number(b && b.order) || 0));
    const prefer = String(opts.preferAccountId || "");
    const currentId = String(opts.currentId || "");
    const currentRfc = normalizeMessageId(opts.currentMessageId);
    const resume = opts.resume && typeof opts.resume === "object" && !Array.isArray(opts.resume) ? opts.resume : {};
    const seenIds = new Set(Array.isArray(resume.seenIds) ? resume.seenIds.map((id) => String(id)) : []);
    const seenRfc = new Set(Array.isArray(resume.seenRfc) ? resume.seenRfc.map((id) => String(id)) : []);
    const buffers = resume.buffers && typeof resume.buffers === "object" ? resume.buffers : {};
    const bufferIds = new Set();
    for (const rows of Object.keys(buffers)) {
      const list = buffers[rows];
      if (!Array.isArray(list)) continue;
      for (const row of list) {
        if (row && row.id != null) bufferIds.add(String(row.id));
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
        if (seenIds.has(rowId) || pooledIds.has(rowId)) continue;
        const rfc = normalizeMessageId(hit.messageId);
        if (rfc && seenRfc.has(rfc) && !bufferIds.has(rowId)) continue;
        pooledIds.add(rowId);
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
        winner = rows.slice().sort((a, b) => a.order - b.order || String(a.id).localeCompare(String(b.id)))[0];
      }
      survivors.push(winner);
      seenRfc.add(rfc);
      for (const row of rows) {
        if (row.id !== winner.id) seenIds.add(row.id);
      }
    }

    survivors.sort((a, b) => compareRows(a, b, prefer));
    const page = survivors.slice(0, SENDER_PAGE_SIZE);
    const rest = survivors.slice(SENDER_PAGE_SIZE);
    const markCurrent = (row) => {
      const rfc = normalizeMessageId(row.messageId);
      row.current = row.id === currentId || (!!currentRfc && rfc === currentRfc);
    };
    for (const row of page) {
      markCurrent(row);
      seenIds.add(row.id);
    }
    for (const row of rest) markCurrent(row);

    const nextBuffers = {};
    for (const row of rest) {
      if (!nextBuffers[row.accountId]) nextBuffers[row.accountId] = [];
      nextBuffers[row.accountId].push(publicRow(row));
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
