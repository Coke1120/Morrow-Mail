/* Local recipient suggestions. No provider calls, contacts scopes, or writes. */
(function (root, factory) {
  if (typeof module === "object" && module.exports) module.exports = factory(require("./compose-policy"));
  else root.morrowRecipientSuggest = factory(root.morrowComposePolicy);
})(typeof window === "object" ? window : globalThis, function (policy) {
  // One extra sighting is worth a week against the latest time we saw the address.
  const EXTRA_SIGHTING_MS = 7 * 24 * 60 * 60 * 1000;
  const SUGGEST_LIMIT = 8;

  const UNQUOTED_BARE_EMAIL = /(?:^|\s)[^\s<>@,;:"\\()]+@[^\s<>@,;:"\\()]+\.[^\s<>@,;:"\\()]+(?:\s|$)/;

  function cleanName(value) {
    if (typeof value !== "string") return "";
    const trimmed = value.trim();
    if (!trimmed) return "";
    const text = /^"(?:[^"\\]|\\.)*"$/.test(trimmed)
      ? trimmed.slice(1, -1).replace(/\\(.)/g, "$1").trim()
      : trimmed.replace(/^"(.*)"$/, "$1").trim();
    if (!text || text.length > 200 || /[\u0000-\u001f\u007f]/.test(text)) return "";
    return text;
  }

  function stripCommentsOutsideQuotes(value) {
    let out = "";
    let quote = false;
    let commentDepth = 0;
    for (let i = 0; i < value.length; i += 1) {
      const ch = value[i];
      if (quote) {
        out += ch;
        if (ch === "\\" && i + 1 < value.length) {
          i += 1;
          out += value[i];
        } else if (ch === '"') {
          quote = false;
        }
        continue;
      }
      if (commentDepth > 0) {
        if (ch === "\\") {
          if (i + 1 >= value.length) return "";
          i += 1;
          continue;
        }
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
    if (quote || commentDepth > 0) return "";
    return out.trim();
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

  function nameFromHeader(value, email) {
    const stripped = stripCommentsOutsideQuotes(String(value || ""));
    if (!stripped) return "";
    let quote = false;
    let inAngle = false;
    let angleStart = -1;
    let lastAngle = null;
    let hasTrailing = false;
    for (let i = 0; i < stripped.length; i += 1) {
      const ch = stripped[i];
      if (quote) {
        if (ch === "\\") {
          if (i + 1 >= stripped.length) return "";
          i += 1;
          continue;
        }
        if (ch === '"') quote = false;
        continue;
      }
      if (inAngle) {
        if (ch === "<") return "";
        if (ch === ">") {
          lastAngle = { start: angleStart, end: i };
          inAngle = false;
          hasTrailing = false;
        }
        continue;
      }
      if (ch === '"') {
        quote = true;
        if (lastAngle) hasTrailing = true;
        continue;
      }
      if (ch === "<") {
        inAngle = true;
        angleStart = i;
        continue;
      }
      if (lastAngle && !/\s/.test(ch)) hasTrailing = true;
    }
    if (quote || inAngle || !lastAngle || hasTrailing) return "";
    const rawPrefix = stripped.slice(0, lastAngle.start);
    if (hasUnquotedBareEmail(rawPrefix)) return "";
    const name = cleanName(rawPrefix);
    if (!name || name.toLowerCase() === email) return "";
    return name;
  }

  function people(row) {
    const out = [];
    const directFrom = policy.address(row.from_address);
    if (directFrom) {
      const name = typeof row.from_display_name === "string"
        ? cleanName(row.from_display_name)
        : nameFromHeader(row.from_addr, directFrom);
      out.push({ email: directFrom, name });
    } else if (row.from_addr) {
      const entries = policy.splitAddresses(row.from_addr);
      const useRowName = entries.length === 1 && typeof row.from_display_name === "string";
      for (const entry of entries) {
        const email = policy.address(entry);
        if (!email) continue;
        const name = useRowName ? cleanName(row.from_display_name) : nameFromHeader(entry, email);
        out.push({ email, name });
      }
    }
    for (const field of ["to_json", "cc_json", "bcc_json"]) {
      let list = row[field];
      if (typeof list === "string") {
        try { list = JSON.parse(list || "[]"); } catch { list = []; }
      }
      if (!Array.isArray(list)) continue;
      for (const item of list) {
        const email = policy.address(typeof item === "string" ? item : (item && (item.address || item.email)));
        if (!email) continue;
        const source = typeof item === "string" ? item : (item && (item.name ? item.name + " <" + email + ">" : email));
        out.push({ email, name: nameFromHeader(source, email) });
      }
    }
    return out;
  }

  function score(row) {
    return row.lastSeen + (row.count - 1) * EXTRA_SIGHTING_MS;
  }

  function rank(rows) {
    const seen = new Set();
    const by = new Map();
    for (const row of rows || []) {
      if (!row || Number(row.is_draft) === 1) continue;
      const messageKey = String(row.account_id || "") + "\0" + String(row.gmail_id || row.id || "");
      const seenAt = Number(row.list_sort_ts) || 0;
      for (const person of people(row)) {
        const once = messageKey + "\0" + person.email;
        if (seen.has(once)) continue;
        seen.add(once);
        let slot = by.get(person.email);
        if (!slot) {
          slot = { email: person.email, name: "", count: 0, lastSeen: 0 };
          by.set(person.email, slot);
        }
        slot.count += 1;
        if (seenAt >= slot.lastSeen) {
          slot.lastSeen = seenAt;
          if (person.name) slot.name = person.name;
        } else if (!slot.name && person.name) slot.name = person.name;
      }
    }
    return [...by.values()].sort((a, b) => score(b) - score(a) || b.lastSeen - a.lastSeen || a.email.localeCompare(b.email));
  }

  function queryOf(token) {
    const text = String(token || "").trim().toLowerCase();
    if (!text) return "";
    const angle = text.lastIndexOf("<");
    const sliced = angle >= 0 ? text.slice(angle + 1).replace(/[>"]/g, "").trim() : text;
    return sliced.replace(/[\u0000-\u001f]/g, "").slice(0, 200);
  }

  function* recipientRanges(text, { trailingComments = false } = {}) {
    let quote = false;
    let angle = false;
    let commentDepth = 0;
    let mailboxEnd;
    let checkedBarePrefix = false;
    let start = 0;
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (commentDepth > 0) {
        if (ch === "\\") i += 1;
        else if (ch === "(") commentDepth += 1;
        else if (ch === ")") commentDepth -= 1;
        continue;
      }
      if (quote) {
        if (ch === "\\") { i += 1; continue; }
        if (ch === '"') quote = false;
        continue;
      }
      if (!angle && ch === "(") {
        if (trailingComments && !checkedBarePrefix) {
          checkedBarePrefix = true;
          if (mailboxEnd === undefined) {
            const prefix = text.slice(start, i).trim();
            if (prefix && !/[()]/.test(prefix) && policy.address(prefix) === prefix.toLowerCase()) mailboxEnd = i;
          }
        }
        commentDepth = 1;
        continue;
      }
      if (mailboxEnd !== undefined) {
        if (/\s/.test(ch)) continue;
        if (ch !== "," && ch !== ";") mailboxEnd = undefined;
      }
      if (ch === '"') { quote = true; continue; }
      if (ch === "<") { angle = true; continue; }
      if (ch === ">") {
        if (trailingComments && angle) mailboxEnd = i + 1;
        angle = false;
        continue;
      }
      if (!angle && (ch === "," || ch === ";")) {
        yield mailboxEnd !== undefined ? { start, end: i, mailboxEnd } : { start, end: i };
        start = i + 1;
        mailboxEnd = undefined;
        checkedBarePrefix = false;
      }
    }
    const end = text.length;
    yield mailboxEnd !== undefined && commentDepth === 0 ? { start, end, mailboxEnd } : { start, end };
  }

  function recipientAt(value, selectionStart, selectionEnd = selectionStart) {
    const text = String(value ?? "");
    const start = selectionStart ?? text.length;
    const end = selectionEnd ?? start;
    for (const range of recipientRanges(text)) {
      if (start <= range.end) return end <= range.end ? range : null;
    }
    return null;
  }

  function parts(value) {
    const text = String(value ?? "");
    const { start } = recipientAt(text);
    return { head: text.slice(0, start), token: text.slice(start) };
  }

  function activeQuery(value, range = recipientAt(value)) {
    return range ? queryOf(String(value ?? "").slice(range.start, range.end)) : "";
  }

  function usedAddresses(value, active = recipientAt(value)) {
    const text = String(value ?? "");
    const used = new Set();
    for (const range of recipientRanges(text, { trailingComments: true })) {
      if (active && range.start <= active.start && active.end <= range.end) continue;
      const email = policy.address(text.slice(range.start, range.mailboxEnd ?? range.end));
      if (email) used.add(email);
    }
    return used;
  }

  function matches(row, needle) {
    if (row.email.includes(needle)) return true;
    const name = (row.name || "").toLowerCase();
    return !!(name && name.includes(needle));
  }

  function filter(ranked, query) {
    const needle = typeof query === "string" ? queryOf(query) : "";
    if (!needle) return [];
    const out = [];
    for (const row of ranked || []) {
      if (!matches(row, needle)) continue;
      out.push({ email: row.email, name: row.name || "" });
      if (out.length >= SUGGEST_LIMIT) break;
    }
    return out;
  }

  function formatRecipient(email, name) {
    const address = policy.address(email);
    if (!address) return "";
    const clean = cleanName(name);
    if (!clean) return address;
    if (/[()<>@,;:\\".[\]]/.test(clean)) return `"${clean.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}" <${address}>`;
    return `${clean} <${address}>`;
  }

  function applyChoice(value, choice, range = recipientAt(value)) {
    const text = String(value ?? "");
    const label = formatRecipient(choice && choice.email, choice && choice.name);
    if (!label || !range) return text;
    const head = text.slice(0, range.start);
    if (range.end < text.length) {
      const token = text.slice(range.start, range.end);
      const leading = token.match(/^\s*/)[0];
      const trailing = token.slice(leading.length).match(/\s*$/)[0];
      return head + leading + label + trailing + text.slice(range.end);
    }
    const gap = head && !/\s$/.test(head) ? " " : "";
    return head + gap + label + ", ";
  }

  function keyAction(key, open, index) {
    if (!open) return "";
    if (key === "ArrowDown") return "next";
    if (key === "ArrowUp") return "prev";
    if (key === "Escape") return "close";
    if (key === "Enter" && Number(index) >= 0) return "choose";
    return "";
  }

  return {
    EXTRA_SIGHTING_MS,
    SUGGEST_LIMIT,
    rank,
    filter,
    recipientRanges,
    recipientAt,
    activeQuery,
    usedAddresses,
    applyChoice,
    keyAction,
    parts,
  };
});
