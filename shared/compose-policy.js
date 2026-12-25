/* Shared by the host and the bundled renderer. No provider calls or writes. */
(function (root, factory) {
  if (typeof module === "object" && module.exports) module.exports = factory();
  else root.morrowComposePolicy = factory();
})(typeof window === "object" ? window : globalThis, function () {
  const BARE_EMAIL = /^[^\s<>@,;:"\\]+@[^\s<>@,;:"\\]+\.[^\s<>@,;:"\\]+$/;

  function stripComments(text) {
    let out = "";
    let quote = false;
    let commentDepth = 0;
    for (let i = 0; i < text.length; i += 1) {
      const ch = text[i];
      if (quote) {
        out += ch;
        if (ch === "\\" && i + 1 < text.length) {
          i += 1;
          out += text[i];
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

  function address(value) {
    const text = String(value || "").trim();
    if (!text || /[\r\n\x00]/.test(text)) return "";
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
          if (i + 1 >= text.length) return "";
          i += 1;
          continue;
        }
        if (ch === '"') quote = false;
        continue;
      }
      if (commentDepth > 0) {
        if (ch === "\\") {
          if (i + 1 >= text.length) return "";
          i += 1;
          continue;
        }
        if (ch === "(") commentDepth += 1;
        else if (ch === ")") commentDepth -= 1;
        continue;
      }
      if (inAngle) {
        if (ch === "<") return "";
        if (ch === ">") {
          lastAngle = text.slice(angleStart + 1, i);
          inAngle = false;
          hasTrailingBody = false;
        }
        continue;
      }
      if (ch === '"') {
        quote = true;
        if (lastAngle !== null) hasTrailingBody = true;
        continue;
      }
      if (ch === "(") { commentDepth = 1; continue; }
      if (ch === "<") {
        inAngle = true;
        angleStart = i;
        continue;
      }
      if (ch === "," || ch === ";") return "";
      if (lastAngle !== null && !/\s/.test(ch)) {
        hasTrailingBody = true;
      }
    }
    if (quote || commentDepth > 0 || inAngle || hasTrailingBody) return "";
    const bare = (lastAngle !== null ? lastAngle : stripComments(text)).trim().toLowerCase();
    return BARE_EMAIL.test(bare) ? bare : "";
  }

  function splitAddresses(text) {
    const source = String(text || "");
    const out = [];
    let start = 0;
    let quote = false;
    let commentDepth = 0;
    let angle = false;
    for (let i = 0; i < source.length; i += 1) {
      const ch = source[i];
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
      if (!angle && (ch === "," || ch === ";")) {
        const piece = source.slice(start, i).trim();
        if (piece) out.push(piece);
        start = i + 1;
      }
    }
    const tail = source.slice(start).trim();
    if (tail) out.push(tail);
    return out;
  }

  function addresses(value) {
    const list = Array.isArray(value) ? value : [value];
    return [...new Set(list.flatMap((item) => {
      if (Array.isArray(item)) return addresses(item);
      if (item && typeof item === "object") return addresses(item.address || item.email || item.value);
      return splitAddresses(item).map(address).filter(Boolean);
    }))];
  }

  function domain(value) {
    const text = String(value || "").trim().toLowerCase().replace(/^@/, "");
    return text.length <= 253 && text.split(".").length > 1 && text.split(".").every((part) =>
      /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(part)) ? text : "";
  }

  function emptySettings() { return { ccByDomain: {}, bccByDomain: {}, accounts: {} }; }

  function displayName(value) {
    if (typeof value !== "string" || value.length > 200 || /[\x00-\x1f\x7f-\x9f\u2028\u2029]/.test(value)) {
      throw new Error("Use a sender name of at most 200 characters, without line breaks or control characters.");
    }
    return value.trim();
  }

  function providerName(value) {
    if (typeof value !== "string") return "";
    try { return displayName(value); } catch { return ""; }
  }

  // Plain-text preview only. MIME quoting/encoding belongs to MailComposer.
  function senderPreview(email, name) { return name ? name + " <" + email + ">" : email; }

  function normalizeAddressMap(source, label) {
    const entries = Object.entries(source || {});
    if (entries.length > 100) throw new Error(`Use at most 100 ${label} domains.`);
    const map = {};
    for (const [key, value] of entries) {
      const name = domain(key);
      if (!name || !Array.isArray(value) || value.length > 100) throw new Error(`Each ${label} domain needs a list of at most 100 addresses.`);
      const rows = value.map(address);
      if (rows.some((item) => !item)) throw new Error(`Enter valid ${label} email addresses.`);
      if (Object.hasOwn(map, name)) throw new Error(`Each ${label} domain can appear only once.`);
      map[name] = [...new Set(rows)];
    }
    return map;
  }

  function normalizeSettings(input) {
    if (!input || typeof input !== "object" || Array.isArray(input)) throw new Error("Expected compose settings.");
    const result = emptySettings();
    result.ccByDomain = normalizeAddressMap(input.ccByDomain, "CC");
    result.bccByDomain = normalizeAddressMap(input.bccByDomain, "BCC");
    const accounts = Object.entries(input.accounts || {});
    if (accounts.length > 100) throw new Error("Too many mailbox mappings.");
    for (const [id, value] of accounts) {
      if (!id || id.length > 200 || ["__proto__", "constructor", "prototype"].includes(id) || !value || typeof value !== "object") throw new Error("Invalid mailbox mapping.");
      const aliases = value.aliases || [];
      if (!Array.isArray(aliases) || aliases.length > 100) throw new Error("Use at most 100 aliases per mailbox.");
      const seen = new Set();
      const mapped = aliases.map((row) => {
        const email = address(row && row.address);
        const key = row && row.domain ? domain(row.domain) : "";
        if (!email || (row.domain && !key) || seen.has(email)) throw new Error("Each alias needs a unique email and an optional valid CC domain.");
        seen.add(email);
        return { address: email, domain: key };
      });
      const preferred = value.preferredFromAddress ? address(value.preferredFromAddress) : "";
      const defaultDomain = value.defaultDomain ? domain(value.defaultDomain) : "";
      if ((value.preferredFromAddress && !preferred) || (value.defaultDomain && !defaultDomain)) throw new Error("Enter a valid preferred From address and default CC domain.");
      if (value.skipReplySignatures != null && typeof value.skipReplySignatures !== "boolean") throw new Error("Expected true or false for skipping automatic reply signatures.");
      result.accounts[id] = { aliases: mapped, preferredFromAddress: preferred, defaultDomain, skipReplySignatures: value.skipReplySignatures === true };
      if (value.senderNames != null) {
        if (typeof value.senderNames !== "object" || Array.isArray(value.senderNames)) throw new Error("Expected sender names by exact email address.");
        const entries = Object.entries(value.senderNames);
        if (entries.length > 200) throw new Error("Use at most 200 sender names per mailbox.");
        const names = {};
        for (const [key, name] of entries) {
          const email = address(key);
          if (!email || email !== key.trim().toLowerCase() || Object.hasOwn(names, email)) throw new Error("Each sender name needs a unique exact email address.");
          names[email] = displayName(name);
        }
        result.accounts[id].senderNames = names;
      }
    }
    return result;
  }

  function accountSettings(settings, account) {
    const acctId = account && typeof account === "object" && typeof account.id === "string" ? account.id : "";
    return (acctId && settings && typeof settings === "object" && settings.accounts && typeof settings.accounts === "object" && Object.hasOwn(settings.accounts, acctId) && settings.accounts[acctId]) || {};
  }

  function identities(account, settings) {
    const acct = account && typeof account === "object" ? account : {};
    const primary = address(acct.email);
    const rows = new Map(primary ? [[primary, { email: primary, source: "account", verified: true }]] : []);
    for (const item of Array.isArray(acct.sendAs) ? acct.sendAs : []) {
      if (!item || typeof item !== "object") continue;
      const email = address(item.email || item.sendAsEmail);
      if (!email || item.verificationStatus === "pending" || item.verified === false) continue;
      rows.set(email, { ...item, email, source: item.source || "provider" });
    }
    const prefs = accountSettings(settings, acct);
    const configured = [...(Array.isArray(prefs.aliases) ? prefs.aliases : [])];
    const prefAddr = address(prefs.preferredFromAddress);
    if (prefAddr) configured.push({ address: prefAddr });
    for (const item of configured) {
      const aliasAddr = address(item && typeof item === "object" ? item.address : "");
      if (aliasAddr && !rows.has(aliasAddr)) rows.set(aliasAddr, { email: aliasAddr, source: "configured", verified: false });
    }
    const primaryRow = rows.get(primary);
    const primaryName = primaryRow?.source === "gmail" ? providerName(primaryRow.name) : providerName(acct.senderName || acct.display_name || acct.name);
    const senderNames = prefs && prefs.senderNames && typeof prefs.senderNames === "object" && !Array.isArray(prefs.senderNames) ? prefs.senderNames : null;
    return [...rows.values()].map((row) => {
      const ownName = providerName(row.name);
      const defaultName = row.source === "gmail" ? (ownName || primaryName) : (ownName || (row.email === primary ? primaryName : ""));
      const overridden = !!(senderNames && Object.hasOwn(senderNames, row.email));
      return { ...row, isPrimary: row.email === primary, defaultName,
        displayName: overridden ? providerName(senderNames[row.email]) : defaultName,
        nameSource: overridden ? "morrow" : row.source === "gmail" ? "gmail" : defaultName ? "account" : "address",
        nameOverridden: overridden };
    });
  }

  function preferredFrom(account, settings) {
    const acct = account && typeof account === "object" ? account : {};
    const rows = identities(acct, settings);
    const prefs = accountSettings(settings, acct);
    const selected = address(prefs.preferredFromAddress || acct.preferredFromAddress);
    return (rows.find((row) => row.email === selected) || rows.find((row) => row.isDefault) || rows[0] || {}).email || "";
  }

  function policyDomain(fromAddress, account, settings) {
    const from = address(fromAddress);
    const prefs = accountSettings(settings, account);
    const aliases = Array.isArray(prefs.aliases) ? prefs.aliases : [];
    const mapped = aliases.find((row) => row && typeof row === "object" && row.address === from && row.domain);
    if (mapped) return mapped.domain;
    return from.split("@")[1] || "";
  }

  function ccDomain(fromAddress, account, settings, kind) {
    const key = policyDomain(fromAddress, account, settings);
    const prefs = accountSettings(settings, account);
    const ccMap = (settings && typeof settings === "object" && settings.ccByDomain && typeof settings.ccByDomain === "object") ? settings.ccByDomain : {};
    if ((!kind || kind === "new") && !Object.hasOwn(ccMap, key) && prefs.defaultDomain) return prefs.defaultDomain;
    return key;
  }

  function recipientDefaults(fromAddress, account, settings, kind) {
    const policyKey = policyDomain(fromAddress, account, settings);
    const ccKey = ccDomain(fromAddress, account, settings, kind);
    const ccMap = (settings && typeof settings === "object" && settings.ccByDomain && typeof settings.ccByDomain === "object") ? settings.ccByDomain : {};
    const bccMap = (settings && typeof settings === "object" && settings.bccByDomain && typeof settings.bccByDomain === "object") ? settings.bccByDomain : {};
    return { policyDomain: policyKey, ccDomain: ccKey, cc: Object.hasOwn(ccMap, ccKey) ? ccMap[ccKey] : [], bcc: Object.hasOwn(bccMap, policyKey) ? bccMap[policyKey] : [] };
  }

  function resolve(account, message, settings, kind, explicitFrom) {
    const acct = account && typeof account === "object" ? account : {};
    const rows = identities(acct, settings);
    const mine = new Set(rows.map((row) => row.email));
    const primary = address(acct.email);
    const headers = (message && typeof message === "object" && message.recipientHeaders && typeof message.recipientHeaders === "object") ? message.recipientHeaders : {};
    // Prefer an owned business alias over a delivery hop addressed to primary Gmail.
    const candidates = addresses([
      ...(Array.isArray(headers.originalTo) ? headers.originalTo : []),
      ...(Array.isArray(headers.envelopeTo) ? headers.envelopeTo : []),
      ...(Array.isArray(headers.deliveredTo) ? headers.deliveredTo : []),
      ...addresses(message && message.to), ...addresses(message && message.cc), ...addresses(message && message.bcc),
    ]).filter((email) => mine.has(email));
    const received = candidates.find((email) => email !== primary) || candidates[0] || "";
    const ownFrom = addresses(message && (message.fromAddress || message.from)).find((email) => mine.has(email));
    const fromAddress = address(explicitFrom) || received || ownFrom || preferredFrom(acct, settings);
    const defaults = recipientDefaults(fromAddress, acct, settings, kind);
    return { fromAddress, fromDisplayName: rows.find((row) => row.email === fromAddress)?.displayName || "", receivedAddress: received, domain: defaults.ccDomain, policyDomain: defaults.policyDomain,
      sendAs: rows, selfAddresses: [...mine], defaultCc: defaults.cc, defaultBcc: defaults.bcc,
      fallback: !!message && !received && !ownFrom && !explicitFrom };
  }

  function seedRecipients(base, defaults, exclude, self) {
    const seen = new Set(addresses([...(exclude || []), ...(self || [])]));
    for (const email of addresses(base)) seen.add(email);
    const added = addresses(defaults).filter((email) => {
      if (seen.has(email)) return false;
      seen.add(email);
      return true;
    });
    return [String(base || "").trim(), ...added].filter(Boolean).join(", ");
  }

  function openRecipientSeeds(savedRecipients, ccText, bccText) {
    const locked = !!savedRecipients;
    return { cc: { base: ccText == null ? "" : String(ccText), locked }, bcc: { base: bccText == null ? "" : String(bccText), locked } };
  }

  function applyRecipientSeeds(seeds, defaults, fields, self) {
    const fallbackSeeds = openRecipientSeeds(false, "", "");
    const safeSeeds = seeds && typeof seeds === "object" ? seeds : fallbackSeeds;
    const ccSeed = safeSeeds.cc && typeof safeSeeds.cc === "object" ? safeSeeds.cc : fallbackSeeds.cc;
    const bccSeed = safeSeeds.bcc && typeof safeSeeds.bcc === "object" ? safeSeeds.bcc : fallbackSeeds.bcc;
    const lists = defaults || {};
    const current = fields || {};
    const bccExclude = bccSeed.locked ? current.bcc : bccSeed.base;
    const cc = ccSeed.locked ? current.cc : seedRecipients(ccSeed.base, lists.cc, [current.to, bccExclude], self);
    const bcc = bccSeed.locked ? current.bcc : seedRecipients(bccSeed.base, lists.bcc, [current.to, cc], self);
    return { to: current.to, cc, bcc };
  }

  function normalizeDomainKeys(tokens) {
    if (tokens == null) return [];
    if (!Array.isArray(tokens)) throw new Error("Expected a list of signature domains.");
    if (tokens.length > 100) throw new Error("Use at most 100 signature domains.");
    const seen = new Set();
    const keys = [];
    for (const token of tokens) {
      const name = domain(token);
      if (!name) throw new Error("Enter a valid signature domain.");
      if (seen.has(name)) throw new Error("Each signature domain can appear only once.");
      seen.add(name);
      keys.push(name);
    }
    return keys;
  }

  return { address, splitAddresses, addresses, domain, displayName, senderPreview, emptySettings, normalizeSettings, accountSettings, identities, preferredFrom,
    policyDomain, ccDomain, recipientDefaults, resolve, seedRecipients, openRecipientSeeds, applyRecipientSeeds,
    normalizeDomainKeys };
});
