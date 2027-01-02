(function (root, factory) {
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowSpamBlock = api;
})(typeof window === "object" ? window : globalThis, function () {
  "use strict";

  const NO_JUNK_FOLDER_MESSAGE = "IMAP server has no Spam or Junk folder. Create a \u201cJunk\u201d folder or move to Trash.";
  const NO_JUNK_OR_TRASH_MESSAGE = "IMAP server has no Junk or Trash folder. Create a \u201cJunk\u201d folder first.";
  const SELF_BLOCK_MESSAGE = "You cannot block your own email address.";
  const INVALID_EMAIL_MESSAGE = "Enter a valid email address.";
  const PROTECTED_GMAIL_LABELS = new Set(["__gmail_all__", "SENT", "DRAFT", "TRASH", "SPAM", "UNREAD", "STARRED", "IMPORTANT", "CHAT"]);
  const SPAM_UNDO_TIMEOUT_MS = 8000;
  const SVG_NS = "http://www.w3.org/2000/svg";

  let host = null;
  let dialogSession = null;
  let blockedLoadGen = 0;
  let spamUndoSession = null;
  let spamUndoSerial = 0;
  const markSpamInflight = new Set();
  const wiredToasts = new WeakSet();

  function isDialogBusy() {
    return !!dialogSession?.busy;
  }
  let blockedState = {
    loading: false,
    rows: [],
    grantMissing: [],
    errors: [],
    filterAccountId: "",
    query: "",
    addAccountId: "",
  };
  const unblockBusy = new Set();

  function el(id) {
    return typeof document === "object" && typeof document.getElementById === "function"
      ? document.getElementById(id)
      : null;
  }

  function makeIcon(familyClass, shapes, size = 14) {
    if (typeof document !== "object" || typeof document.createElementNS !== "function") return null;
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", `ico ${familyClass}`);
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", String(size));
    svg.setAttribute("height", String(size));
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    for (const shape of shapes) {
      const node = document.createElementNS(SVG_NS, shape.tag);
      if (shape.part) node.setAttribute("class", `ico-p ${shape.part}`);
      for (const [k, v] of Object.entries(shape.attrs || {})) {
        node.setAttribute(k, String(v));
      }
      if (Array.isArray(shape.children)) {
        for (const child of shape.children) {
          const childNode = document.createElementNS(SVG_NS, child.tag);
          if (child.part) childNode.setAttribute("class", `ico-p ${child.part}`);
          for (const [ck, cv] of Object.entries(child.attrs || {})) {
            childNode.setAttribute(ck, String(cv));
          }
          node.appendChild(childNode);
        }
      }
      svg.appendChild(node);
    }
    return svg;
  }

  function shieldIcon(size = 14) {
    return makeIcon("ico-shield", [
      { tag: "path", part: "ico-shield-body", attrs: { d: "M12 2l8 4v6c0 5.5-3.4 9.7-8 11-4.6-1.3-8-5.5-8-11V6l8-4z" } },
      { tag: "path", part: "ico-stem", attrs: { d: "M12 8v5" } },
      { tag: "path", part: "ico-dot", attrs: { d: "M12 16h.01" } },
    ], size);
  }

  function banIcon(size = 14) {
    return makeIcon("ico-ban", [
      { tag: "circle", attrs: { cx: 12, cy: 12, r: 9 } },
      { tag: "line", part: "ico-slash", attrs: { x1: 5.6, y1: 5.6, x2: 18.4, y2: 18.4 } },
    ], size);
  }

  function keyIcon(size = 14) {
    return makeIcon("ico-key", [
      {
        tag: "g",
        part: "ico-key-body",
        children: [
          { tag: "circle", attrs: { cx: 7.5, cy: 15.5, r: 5.5 } },
          { tag: "path", attrs: { d: "m21 2-9.6 9.6" } },
          { tag: "path", attrs: { d: "m15.5 7.5 3 3L22 7l-3-3" } },
        ],
      },
    ], size);
  }

  function closeIcon(size = 13) {
    return makeIcon("ico-close", [
      {
        tag: "g",
        part: "ico-cross",
        children: [
          { tag: "line", attrs: { x1: 18, y1: 6, x2: 6, y2: 18 } },
          { tag: "line", attrs: { x1: 6, y1: 6, x2: 18, y2: 18 } },
        ],
      },
    ], size);
  }

  function setButtonIconLabel(btn, svg, label) {
    if (!btn) return;
    if (svg && typeof document === "object" && typeof document.createTextNode === "function") {
      btn.replaceChildren(svg, document.createTextNode(label));
    } else {
      btn.textContent = label;
    }
  }

  function isAscii(text) {
    return /^[\x00-\x7f]*$/.test(text);
  }

  function normalizeSingleAddress(candidate) {
    if (!candidate || candidate.length > 200) return "";
    if (/[\s\x00-\x1f\x7f"'()[\]<>,;:\\/]/.test(candidate)) return "";
    const at = candidate.indexOf("@");
    if (at <= 0 || candidate.indexOf("@", at + 1) !== -1) return "";
    const local = candidate.slice(0, at);
    const domain = candidate.slice(at + 1);
    if (!local || local.length > 64 || !domain || !isAscii(local) || !isAscii(domain)) return "";
    const labels = domain.split(".");
    if (labels.length < 2) return "";
    for (const label of labels) {
      if (!label || label.length > 63 || label.startsWith("-") || label.endsWith("-")) return "";
      if (!/^[A-Za-z0-9-]+$/.test(label)) return "";
    }
    const tld = labels[labels.length - 1];
    if (tld.length < 2 || /^[0-9]+$/.test(tld)) return "";
    return candidate.toLowerCase();
  }

  function stripBalancedComments(text) {
    let out = "";
    let inQuote = false;
    let commentDepth = 0;
    for (let i = 0; i < text.length; i += 1) {
      const ch = text[i];
      if (inQuote) {
        out += ch;
        if (ch === "\\") {
          if (i + 1 >= text.length) return null;
          i += 1;
          out += text[i];
        } else if (ch === '"') {
          inQuote = false;
        }
        continue;
      }
      if (commentDepth > 0) {
        if (ch === "\\") {
          if (i + 1 >= text.length) return null;
          i += 1;
          continue;
        }
        if (ch === "(") {
          commentDepth += 1;
        } else if (ch === ")") {
          commentDepth -= 1;
          if (commentDepth === 0) out += " ";
        }
        continue;
      }
      if (ch === '"') {
        inQuote = true;
        out += ch;
        continue;
      }
      if (ch === "(") {
        commentDepth = 1;
        continue;
      }
      if (ch === ")") {
        return null;
      }
      out += ch;
    }
    if (inQuote || commentDepth !== 0) return null;
    return out;
  }

  function normalizeBareEmail(raw) {
    const text = String(raw || "");
    if (/[\r\n]/.test(text)) return "";
    const trimmed = text.trim();
    if (!trimmed || trimmed.length > 512 || /[\x00-\x1f\x7f]/.test(trimmed)) return "";
    const stripped = stripBalancedComments(trimmed);
    if (stripped === null) return "";
    const cleaned = stripped.trim();
    if (!cleaned) return "";
    if (cleaned.includes("<") || cleaned.includes(">")) {
      if (!cleaned.endsWith(">")) return "";
      const idx = cleaned.lastIndexOf("<");
      if (idx < 0) return "";
      const prefix = cleaned.slice(0, idx);
      // Allow "@" inside complete double-quoted display names (including escaped quotes) while still rejecting unquoted spoofing/delimiters.
      const unquotedPrefix = prefix.replace(/"(?:[^"\\]|\\.)*"/g, "");
      if (/[<>@,;\\"\r\n]/.test(unquotedPrefix)) return "";
      return normalizeSingleAddress(cleaned.slice(idx + 1, -1).trim());
    }
    return normalizeSingleAddress(cleaned);
  }

  function extractSenderAddress(email) {
    if (!email || typeof email !== "object") return "";
    for (const candidate of [email.fromAddress, email.from_address, email.from, email.from_addr]) {
      const addr = normalizeBareEmail(candidate);
      if (addr) return addr;
    }
    return "";
  }

  function collectAliasInto(value, out) {
    if (!value) return;
    if (typeof value === "string") {
      const addr = normalizeBareEmail(value);
      if (addr) out.add(addr);
      return;
    }
    if (Array.isArray(value)) {
      for (const item of value) collectAliasInto(item, out);
      return;
    }
    if (typeof value === "object") {
      for (const key of ["email", "address", "from", "fromAddress", "sendAsEmail", "mail"]) {
        if (typeof value[key] === "string") collectAliasInto(value[key], out);
      }
      if (Array.isArray(value.identities)) collectAliasInto(value.identities, out);
      if (Array.isArray(value.aliases)) collectAliasInto(value.aliases, out);
    }
  }

  function collectSelfEmails(accounts) {
    const out = new Set();
    for (const account of Array.isArray(accounts) ? accounts : []) {
      if (!account || typeof account !== "object") continue;
      for (const field of [account.email, account.imapUsername, account.username, account.preferredFromAddress]) {
        const addr = normalizeBareEmail(field);
        if (addr) out.add(addr);
      }
      collectAliasInto(account.sendAs, out);
      collectAliasInto(account.identities, out);
      collectAliasInto(account.aliases, out);
      if (typeof account.sendAsJson === "string" && account.sendAsJson.trim()) {
        try { collectAliasInto(JSON.parse(account.sendAsJson), out); } catch { /* ignore invalid json */ }
      }
    }
    return out;
  }

  function isSelfBlock(rawAddr, accounts) {
    const addr = normalizeBareEmail(rawAddr);
    if (!addr) return false;
    return collectSelfEmails(accounts).has(addr);
  }

  function canonicalRole(wellKnownName) {
    if (host?.canonicalFolderRole) return host.canonicalFolderRole(wellKnownName);
    const role = String(wellKnownName || "").trim().toLowerCase().replace(/[\s_-]/g, "");
    if (role === "junk" || role === "junkmail" || role === "junkemail" || role === "spam") return "junkemail";
    if (role === "trash" || role === "deleted" || role === "deletedmessages" || role === "deleteditems") return "deleteditems";
    if (role === "sent" || role === "sentmail" || role === "sentitems") return "sentitems";
    if (role === "draft" || role === "drafts") return "drafts";
    if (role === "inbox") return "inbox";
    if (role === "all" || role === "allmail") return "all";
    return "";
  }

  function foldersOf(account) {
    if (host?.foldersOf) return host.foldersOf(account);
    if (!account || !account.folders) return [];
    return [...(account.folders.primary || []), ...(account.folders.more || [])];
  }

  function accountList() {
    return Array.isArray(host?.state?.accounts) ? host.state.accounts : [];
  }

  function findAccount(accountId) {
    return accountList().find(item => item && item.id === accountId) || null;
  }

  function accountDisplayLabel(account) {
    if (!account) return "Mailbox";
    if (host?.accountLabel) return host.accountLabel(account);
    return account.label || account.name || account.email || account.id || "Mailbox";
  }

  function isLocalMessage(email) {
    if (!email) return false;
    if (host?.isLocalMail) return host.isLocalMail(email);
    return email.accountId === "__local__" || !!email.localOnly;
  }

  function isReaderWindow() {
    return !!(host?.isReaderWindow ? host.isReaderWindow() : document?.documentElement?.dataset?.window === "reader");
  }

  function isGmailApi(account) {
    return String(account?.mailTransport || "").toLowerCase() === "gmail_api";
  }

  function rulesBackend(account) {
    const authKind = String(account?.authKind || account?.auth_kind || "").toLowerCase();
    const profile = String(account?.imapSmtpProfile || account?.profile || account?.platform || "").toLowerCase();
    if (authKind === "oauth2" && (profile === "gmail" || profile === "google")) return "gmail";
    if (authKind === "oauth2" && (profile === "outlook" || profile === "microsoft")) return "microsoft";
    return "imap";
  }

  function findFolderByRole(account, roleName) {
    return foldersOf(account).find(f => f && canonicalRole(f.wellKnownName || f.wellKnown) === roleName) || null;
  }

  function findJunkFolder(account) {
    return findFolderByRole(account, "junkemail")
      || foldersOf(account).find(f => f && (f.providerId === "SPAM" || f.id === "SPAM"))
      || null;
  }

  function findTrashFolder(account) {
    return findFolderByRole(account, "deleteditems");
  }

  function findInboxFolder(account) {
    return findFolderByRole(account, "inbox") || { id: "INBOX", name: "Inbox" };
  }

  function spamEligibility(email, account) {
    if (!email || isLocalMessage(email)) {
      return { allowed: false, inSpam: false, reason: "Not available for Local Folders." };
    }
    if (email.isDraft || email.outbox) {
      return { allowed: false, inSpam: false, reason: "Not available for drafts." };
    }
    const folder = foldersOf(account).find(f => f && String(f.id) === String(email.folderId));
    const role = canonicalRole(folder?.wellKnownName || folder?.wellKnown || email.folderWellKnownName);
    if (role === "drafts") {
      return { allowed: false, inSpam: false, reason: "Drafts cannot be marked as spam." };
    }
    if (role === "sentitems") {
      return { allowed: false, inSpam: false, reason: "Sent mail cannot be marked as spam." };
    }
    const inSpam = role === "junkemail"
      || String(folder?.providerId || "").toUpperCase() === "SPAM"
      || String(email.folderId || "").toUpperCase() === "SPAM";
    return { allowed: true, inSpam, reason: "" };
  }

  function blockEligibility(email, account) {
    if (!email || isLocalMessage(email)) {
      return { allowed: false, addr: "", reason: "Not available for Local Folders." };
    }
    if (email.isDraft || email.outbox) {
      return { allowed: false, addr: "", reason: "Not available for drafts." };
    }
    const folder = foldersOf(account).find(f => f && String(f.id) === String(email.folderId));
    const role = canonicalRole(folder?.wellKnownName || folder?.wellKnown || email.folderWellKnownName);
    if (role === "drafts" || role === "sentitems") {
      return { allowed: false, addr: "", reason: "Not available for sent or draft mail." };
    }
    const addr = extractSenderAddress(email);
    if (!addr) {
      return { allowed: false, addr: "", reason: "No valid sender address." };
    }
    if (isSelfBlock(addr, accountList())) {
      return { allowed: false, addr, reason: SELF_BLOCK_MESSAGE };
    }
    return { allowed: true, addr, reason: "" };
  }

  function blockScopeDescription(backend, account, rule) {
    if (backend === "gmail") {
      return "Server filter · Moves to Trash";
    }
    if (backend === "microsoft") {
      if (rule?.actions?.trash && !rule?.actions?.moveToId) {
        return "Server rule · Moves to Deleted Items";
      }
      return "Server rule · Moves to Junk Email";
    }
    if (rule) {
      if (rule.actions?.trash && !rule.actions?.moveToId) {
        return "Local on-sync rule · Moves to Trash & marks read";
      }
      return "Local on-sync rule · Moves to Junk & marks read";
    }
    const hasJunk = !!findJunkFolder(account);
    const hasTrash = !!findTrashFolder(account);
    if (!hasJunk && hasTrash) return "Local on-sync rule · Moves to Trash & marks read";
    return "Local on-sync rule · Moves to Junk & marks read";
  }

  function blockPreviewDetail(backend, account) {
    if (backend === "gmail") {
      return "Saves a Gmail server filter. Future mail moves to Trash, even offline.";
    }
    if (backend === "microsoft") {
      return "Saves an Outlook server rule. Future mail moves to Junk Email, even offline.";
    }
    const junk = findJunkFolder(account);
    const trash = findTrashFolder(account);
    if (junk) {
      return `Saves a local rule moving new Inbox mail to ${junk.name || junk.id} while Morrow is open.`;
    }
    if (trash) {
      return "No Junk folder found. Saves a local rule moving new Inbox mail to Trash while open.";
    }
    return NO_JUNK_OR_TRASH_MESSAGE;
  }

  function removableGmailLabelsForSpam(email, account) {
    const out = ["INBOX"];
    const folder = foldersOf(account).find(f => f && String(f.id) === String(email.folderId));
    const pid = String(folder?.providerId || folder?.id || email.folderId || "").trim();
    if (pid && !pid.startsWith("__morrow_") && !PROTECTED_GMAIL_LABELS.has(pid) && !out.includes(pid)) {
      out.push(pid);
    }
    return out;
  }

  function currentAccountProof(accountId) {
    return host?.contextAccountProof ? host.contextAccountProof(accountId) : "";
  }

  function assertSessionConnection(session) {
    if (!session) return;
    if (typeof session.contextCurrent === "function" && !session.contextCurrent()) {
      throw new Error("The mailbox changed while confirmation was open. Review the message again.");
    }
    if (session.connectionProof && currentAccountProof(session.accountId) !== session.connectionProof) {
      throw new Error("The mailbox changed while confirmation was open. Review the message again.");
    }
  }

  function assertActionOutcomesOk(data, fallbackMessage) {
    const outcomes = Array.isArray(data?.outcomes) ? data.outcomes : [];
    const failed = outcomes.find(
      row => row && (row.status === "failed" || row.status === "not_attempted" || row.status === "unknown")
    );
    if (failed) {
      throw new Error(failed.error || fallbackMessage || "Could not complete mail action.");
    }
  }

  async function applyGmailSpamChange(email, addLabelIds, removeLabelIds, statusText, undoLabel, options = {}) {
    const account = findAccount(email.accountId);
    const labels = host?.providerLabelTree && host?.providerPayloadFor
      ? host.providerLabelTree(host.providerPayloadFor(account)?.folders || [])
      : [];
    const data = await host.call("mail:modifyMessageLabels", {
      accountId: email.accountId,
      emailId: email.id,
      addLabelIds,
      removeLabelIds,
    });
    if (host?.stampLabelIds) host.stampLabelIds(email, labels, addLabelIds, removeLabelIds, data?.labelIds);
    const currentEmailId = host?.state?.email ? String(host.state.email.id) : "";
    if (currentEmailId === String(email.id) && !isReaderWindow()) {
      host.invalidateReaderOpen?.();
      host.state.email = null;
      host.state.thread = [];
      host.renderReader?.(false);
    }
    if (Array.isArray(host?.state?.emails)) {
      host.state.emails = host.state.emails.filter(row => row && String(row.id) !== String(email.id));
    }
    if (Array.isArray(host?.state?.selectedIds)) {
      host.state.selectedIds = host.state.selectedIds.filter(id => String(id) !== String(email.id));
    }
    if (!options.suppressHostUndo) {
      if (host?.showGmailSpamUndo) {
        host.showGmailSpamUndo(statusText, {
          accountId: email.accountId,
          emailId: email.id,
          addLabelIds: removeLabelIds.slice(),
          removeLabelIds: addLabelIds.slice(),
          label: undoLabel,
        });
      } else {
        host?.showStatus?.(statusText, false);
      }
    }
    if (!isReaderWindow() && host?.loadList) {
      try {
        await host.loadList();
      } catch { /* list refresh error must not swallow a completed spam move or Undo toast */ }
    } else if (isReaderWindow() && host?.renderReader) {
      if (host.state.email) {
        host.state.email.folderId = addLabelIds.includes("SPAM") ? "SPAM" : "INBOX";
        host.state.email.folderWellKnownName = addLabelIds.includes("SPAM") ? "junkemail" : "inbox";
      }
      host.renderReader(false);
    }
    return data;
  }

  async function performMarkAsSpam(email, options = {}) {
    const account = findAccount(email.accountId);
    if (!account) throw new Error("That mailbox is no longer connected.");
    const originFolderId = String(email.folderId || "INBOX");
    const originFolder = foldersOf(account).find(f => f && String(f.id) === originFolderId);
    const originWellKnown = canonicalRole(originFolder?.wellKnownName || originFolder?.wellKnown || email.folderWellKnownName)
      || (originFolderId.toUpperCase() === "INBOX" ? "inbox" : "");
    const originFolderName = originFolder?.name || (originWellKnown === "inbox" ? "Inbox" : originFolderId || "Inbox");
    const connectionProof = currentAccountProof(email.accountId);

    if (isGmailApi(account)) {
      const removeLabelIds = removableGmailLabelsForSpam(email, account);
      await applyGmailSpamChange(
        email,
        ["SPAM"],
        removeLabelIds,
        "Marked as spam.",
        "Restore message from Spam",
        { suppressHostUndo: !!options.useUndoToast }
      );
      return {
        moved: true,
        kind: "gmail_api",
        undoPlan: {
          kind: "gmail_api",
          accountId: email.accountId,
          emailId: email.id,
          email,
          addLabelIds: removeLabelIds.slice(),
          removeLabelIds: ["SPAM"],
          originFolderId,
          originWellKnown,
          originFolderName,
          connectionProof,
          label: "Marked as spam",
        },
      };
    }
    const junk = findJunkFolder(account);
    const destLabel = junk ? (junk.name || junk.id) : "Spam";
    const epoch = !options.useUndoToast && host?.beginRemovalRequest
      ? host.beginRemovalRequest([email], "move", destLabel)
      : undefined;
    const data = await host.call("mail:moveToFolder", {
      emailId: email.id,
      accountId: email.accountId,
      folderId: email.folderId,
      ...(junk ? { targetFolderId: junk.id } : {}),
      targetWellKnown: "junkemail",
    });
    if (options.useUndoToast) {
      assertActionOutcomesOk(data, "Could not mark message as spam.");
    }
    const actionId = data?.pending?.[0]?.actionId || data?.outcomes?.[0]?.actionId || "";
    const opId = data?.opIds?.[0] || data?.outcomes?.[0]?.opId || "";
    const movedEmailId = data?.newEmailId || data?.emailId || data?.outcomes?.[0]?.newId || email.id;
    const spamFolderId = data?.targetFolderId || data?.folderId || (junk ? junk.id : "SPAM");
    if (options.useUndoToast) {
      const currentEmailId = host?.state?.email ? String(host.state.email.id) : "";
      if (currentEmailId === String(email.id) && !isReaderWindow()) {
        host.invalidateReaderOpen?.();
        host.state.email = null;
        host.state.thread = [];
        host.renderReader?.(false);
      }
      if (Array.isArray(host?.state?.emails)) {
        host.state.emails = host.state.emails.filter(row => row && String(row.id) !== String(email.id));
      }
      if (Array.isArray(host?.state?.selectedIds)) {
        host.state.selectedIds = host.state.selectedIds.filter(id => String(id) !== String(email.id));
      }
      if (!isReaderWindow() && host?.loadList) {
        try {
          await host.loadList();
        } catch { /* list refresh error must not swallow a completed spam move or Undo toast */ }
      } else if (isReaderWindow() && host?.renderReader) {
        if (host.state?.email && String(host.state.email.id) === String(email.id)) {
          host.state.email.folderId = spamFolderId;
          host.state.email.folderWellKnownName = "junkemail";
        }
        host.renderReader(false);
      }
    } else if (!isReaderWindow() && host?.finishRemoval) {
      await host.finishRemoval(email, "Marked as spam.", data, destLabel, epoch);
    } else {
      if (host?.state?.email && String(host.state.email.id) === String(email.id) && junk) {
        host.state.email.folderId = junk.id;
        host.state.email.folderWellKnownName = "junkemail";
      }
      host?.renderReader?.(false);
      host?.showStatus?.("Marked as spam.", false);
    }
    return {
      moved: true,
      kind: "move",
      undoPlan: {
        kind: "move",
        accountId: email.accountId,
        emailId: email.id,
        movedEmailId,
        actionId,
        opId,
        email,
        spamFolderId,
        originFolderId,
        originWellKnown,
        originFolderName,
        connectionProof,
        label: "Marked as spam",
      },
    };
  }

  function clearSpamUndoTimers(session) {
    if (!session) return;
    if (session.expireTimer) {
      clearTimeout(session.expireTimer);
      session.expireTimer = 0;
    }
    if (session.tickTimer) {
      clearTimeout(session.tickTimer);
      session.tickTimer = 0;
    }
  }

  function ensureSpamUndoToast() {
    let toast = el("spam-undo-toast");
    if (toast) {
      wireSpamUndoToast(toast);
      return toast;
    }
    if (typeof document !== "object" || !document.body) return null;
    toast = document.createElement("div");
    toast.id = "spam-undo-toast";
    toast.className = "spam-undo-toast";
    toast.setAttribute("role", "status");
    toast.setAttribute("aria-live", "polite");
    toast.setAttribute("aria-atomic", "true");
    toast.hidden = true;

    const text = document.createElement("span");
    text.id = "spam-undo-text";
    text.className = "spam-undo-text";
    text.textContent = "Marked as spam";

    const sep = document.createElement("span");
    sep.className = "spam-undo-sep";
    sep.setAttribute("aria-hidden", "true");
    sep.textContent = "·";

    const undoBtn = document.createElement("button");
    undoBtn.type = "button";
    undoBtn.id = "spam-undo-btn";
    undoBtn.className = "ghost spam-undo-btn";
    undoBtn.dataset.action = "undo-spam";
    undoBtn.textContent = "Undo (8s)";

    const dismissBtn = document.createElement("button");
    dismissBtn.type = "button";
    dismissBtn.id = "spam-undo-dismiss";
    dismissBtn.className = "ghost spam-undo-dismiss";
    dismissBtn.setAttribute("aria-label", "Dismiss");
    const xIcon = closeIcon(13);
    if (xIcon) dismissBtn.appendChild(xIcon);
    else dismissBtn.textContent = "×";

    toast.append(text, sep, undoBtn, dismissBtn);
    document.body.appendChild(toast);
    wireSpamUndoToast(toast);
    return toast;
  }

  function wireSpamUndoToast(toast) {
    if (!toast || wiredToasts.has(toast)) return;
    wiredToasts.add(toast);
    el("spam-undo-btn")?.addEventListener("click", () => {
      executeSpamUndo().catch(() => {});
    });
    el("spam-undo-dismiss")?.addEventListener("click", () => {
      if (!spamUndoSession?.busy) dismissSpamUndoToast();
    });
  }

  function dismissSpamUndoToast(expectedSerial) {
    if (expectedSerial !== undefined && (!spamUndoSession || spamUndoSession.serial !== expectedSerial)) return;
    if (spamUndoSession) {
      clearSpamUndoTimers(spamUndoSession);
      spamUndoSession.expired = true;
      spamUndoSession = null;
    }
    const toast = el("spam-undo-toast");
    if (toast) {
      toast.hidden = true;
      delete toast.dataset.spamUndoActive;
    }
  }

  function paintSpamUndoToast() {
    const toast = ensureSpamUndoToast();
    if (!toast) return;
    if (!spamUndoSession || spamUndoSession.expired) {
      toast.hidden = true;
      delete toast.dataset.spamUndoActive;
      return;
    }
    const textEl = el("spam-undo-text");
    const undoBtn = el("spam-undo-btn");
    const dismissBtn = el("spam-undo-dismiss");
    if (textEl) textEl.textContent = spamUndoSession.label || "Marked as spam";
    if (undoBtn) {
      if (spamUndoSession.busy) {
        undoBtn.disabled = true;
        undoBtn.setAttribute("aria-busy", "true");
        undoBtn.textContent = "Undoing…";
      } else {
        const remainingMs = Math.max(0, spamUndoSession.expiresAt - Date.now());
        const secs = Math.max(1, Math.ceil(remainingMs / 1000));
        undoBtn.disabled = false;
        undoBtn.setAttribute("aria-busy", "false");
        undoBtn.textContent = `Undo (${secs}s)`;
      }
    }
    if (dismissBtn) dismissBtn.disabled = !!spamUndoSession.busy;
    toast.hidden = false;
    toast.dataset.spamUndoActive = "1";
  }

  function showSpamUndoToast(plan, options = {}) {
    if (!plan) return;
    dismissSpamUndoToast();
    const timeoutMs = Number.isFinite(options.timeoutMs) && options.timeoutMs > 0
      ? options.timeoutMs
      : SPAM_UNDO_TIMEOUT_MS;
    const serial = ++spamUndoSerial;
    const session = {
      serial,
      ...plan,
      timeoutMs,
      expiresAt: Date.now() + timeoutMs,
      busy: false,
      expired: false,
      expireTimer: 0,
      tickTimer: 0,
    };
    spamUndoSession = session;
    paintSpamUndoToast();

    const scheduleTick = () => {
      if (!spamUndoSession || spamUndoSession.serial !== serial || spamUndoSession.busy || spamUndoSession.expired) return;
      const remaining = spamUndoSession.expiresAt - Date.now();
      if (remaining <= 0) {
        dismissSpamUndoToast(serial);
        return;
      }
      paintSpamUndoToast();
      spamUndoSession.tickTimer = setTimeout(scheduleTick, Math.min(1000, remaining));
    };

    session.expireTimer = setTimeout(() => {
      if (!spamUndoSession || spamUndoSession.serial !== serial || spamUndoSession.busy) return;
      dismissSpamUndoToast(serial);
    }, timeoutMs);
    if (timeoutMs > 1000) {
      session.tickTimer = setTimeout(scheduleTick, 1000);
    }
  }

  async function executeSpamUndo() {
    if (!spamUndoSession || spamUndoSession.busy || spamUndoSession.expired) return false;
    const s = spamUndoSession;
    s.busy = true;
    clearSpamUndoTimers(s);
    paintSpamUndoToast();
    try {
      if (s.connectionProof && currentAccountProof(s.accountId) !== s.connectionProof) {
        throw new Error("The mailbox changed. Undo is no longer available.");
      }
      const account = findAccount(s.accountId);
      if (!account) throw new Error("That mailbox is no longer connected.");

      if (s.kind === "gmail_api") {
        const labels = host?.providerLabelTree && host?.providerPayloadFor
          ? host.providerLabelTree(host.providerPayloadFor(account)?.folders || [])
          : [];
        const data = await host.call("mail:modifyMessageLabels", {
          accountId: s.accountId,
          emailId: s.emailId,
          addLabelIds: s.addLabelIds.slice(),
          removeLabelIds: s.removeLabelIds.slice(),
        });
        if (host?.stampLabelIds && s.email) {
          host.stampLabelIds(s.email, labels, s.addLabelIds, s.removeLabelIds, data?.labelIds);
        }
        if (!isReaderWindow() && host?.loadList) {
          try {
            await host.loadList();
          } catch { /* list refresh error must not mask a completed undo */ }
        } else if (isReaderWindow() && host?.renderReader) {
          if (host.state?.email && String(host.state.email.id) === String(s.emailId)) {
            host.state.email.folderId = s.originFolderId || "INBOX";
            host.state.email.folderWellKnownName = s.originWellKnown || "inbox";
          }
          host.renderReader(false);
        }
      } else {
        let undoData;
        if (!isReaderWindow() && (s.actionId || s.opId)) {
          undoData = await host.call(
            "mail:undoRemoval",
            s.actionId ? { actionIds: [s.actionId] } : { opIds: [s.opId] }
          );
        } else {
          undoData = await host.call("mail:moveToFolder", {
            emailId: s.movedEmailId || s.emailId,
            accountId: s.accountId,
            folderId: s.spamFolderId,
            targetFolderId: s.originFolderId,
            ...(s.originWellKnown ? { targetWellKnown: s.originWellKnown } : {}),
          });
        }
        assertActionOutcomesOk(undoData, "Could not undo Mark as spam.");
        if (!isReaderWindow() && host?.loadList) {
          try {
            await host.loadList();
          } catch { /* list refresh error must not mask a completed undo */ }
        } else if (isReaderWindow() && host?.renderReader) {
          if (host.state?.email && String(host.state.email.id) === String(s.emailId)) {
            host.state.email.folderId = s.originFolderId;
            host.state.email.folderWellKnownName = s.originWellKnown || "";
          }
          host.renderReader(false);
        }
      }
      dismissSpamUndoToast(s.serial);
      host?.showStatus?.(`Moved back to ${s.originFolderName || "Inbox"}.`, false);
      return true;
    } catch (error) {
      dismissSpamUndoToast(s.serial);
      host?.showStatus?.(error?.message || String(error), true);
      return false;
    }
  }

  async function markAsSpamImmediate(email, options = {}) {
    if (!email) return { moved: false };
    if (typeof options.current === "function" && !options.current()) {
      host?.showStatus?.("The mailbox changed. Review the message again.", true);
      return { moved: false };
    }
    const account = findAccount(email.accountId);
    if (!account) {
      host?.showStatus?.("That mailbox is no longer connected.", true);
      return { moved: false };
    }
    const elig = spamEligibility(email, account);
    if (!elig.allowed) {
      host?.showStatus?.(elig.reason, true);
      return { moved: false };
    }
    if (elig.inSpam) return { moved: false };
    const busyKey = `${email.accountId}:${email.id}`;
    if (markSpamInflight.has(busyKey)) return { moved: false };
    markSpamInflight.add(busyKey);
    try {
      const res = await performMarkAsSpam(email, { useUndoToast: true });
      if (res?.moved && res.undoPlan) {
        showSpamUndoToast(res.undoPlan, { timeoutMs: options.undoTimeoutMs });
      }
      return res;
    } catch (error) {
      host?.showStatus?.(error?.message || String(error), true);
      return { moved: false, error };
    } finally {
      markSpamInflight.delete(busyKey);
    }
  }

  function getSpamUndoState() {
    if (!spamUndoSession || spamUndoSession.expired) {
      return { active: false, busy: false };
    }
    return {
      active: true,
      busy: !!spamUndoSession.busy,
      kind: spamUndoSession.kind,
      accountId: spamUndoSession.accountId,
      emailId: spamUndoSession.emailId,
      actionId: spamUndoSession.actionId || "",
      opId: spamUndoSession.opId || "",
      originFolderId: spamUndoSession.originFolderId,
      expiresAt: spamUndoSession.expiresAt,
      timeoutMs: spamUndoSession.timeoutMs,
    };
  }

  async function performNotSpam(email) {
    const account = findAccount(email.accountId);
    if (!account) throw new Error("That mailbox is no longer connected.");
    if (isGmailApi(account)) {
      await applyGmailSpamChange(email, ["INBOX"], ["SPAM"], "Moved out of Spam to Inbox.", "Move message back to Spam");
      return;
    }
    const inbox = findInboxFolder(account);
    const destLabel = inbox.name || "Inbox";
    const epoch = host?.beginRemovalRequest ? host.beginRemovalRequest([email], "move", destLabel) : undefined;
    const data = await host.call("mail:moveToFolder", {
      emailId: email.id,
      accountId: email.accountId,
      folderId: email.folderId,
      targetFolderId: inbox.id,
      targetWellKnown: "inbox",
    });
    if (!isReaderWindow() && host?.finishRemoval) {
      await host.finishRemoval(email, "Moved to Inbox.", data, destLabel, epoch);
    } else {
      if (host?.state?.email && String(host.state.email.id) === String(email.id)) {
        host.state.email.folderId = inbox.id;
        host.state.email.folderWellKnownName = "inbox";
      }
      host?.renderReader?.(false);
      host?.showStatus?.("Moved to Inbox.", false);
    }
  }

  async function undoGmailSpam(items) {
    const plan = Array.isArray(items) ? items[0] : items;
    if (!plan || !plan.accountId || !plan.emailId) return;
    await host.call("mail:modifyMessageLabels", {
      accountId: plan.accountId,
      emailId: plan.emailId,
      addLabelIds: plan.addLabelIds || [],
      removeLabelIds: plan.removeLabelIds || [],
    });
    host?.showStatus?.("Restored message labels.", false);
    if (!isReaderWindow() && host?.loadList) await host.loadList();
  }

  async function saveBlockSenderRule(account, rawAddr) {
    const addr = normalizeBareEmail(rawAddr);
    if (!addr) {
      const error = new Error(INVALID_EMAIL_MESSAGE);
      error.code = "invalid";
      throw error;
    }
    if (isSelfBlock(addr, accountList())) {
      const error = new Error(SELF_BLOCK_MESSAGE);
      error.code = "self_block";
      throw error;
    }
    const saved = await host.call("mail:saveInboxRule", {
      accountId: account.id,
      rule: {
        kind: "block_sender",
        match: { from: addr },
      },
    });
    return { rule: saved, addr, deduplicated: !!saved?.deduplicated };
  }

  function ensureDialogElement() {
    let dialog = el("spam-block-dialog");
    if (dialog) {
      wireDialogEvents();
      return dialog;
    }
    if (typeof document !== "object" || !document.body) return null;
    dialog = document.createElement("dialog");
    dialog.id = "spam-block-dialog";
    dialog.setAttribute("aria-labelledby", "spam-block-title");
    const form = document.createElement("form");
    form.id = "spam-block-form";
    form.noValidate = true;

    const title = document.createElement("h2");
    title.id = "spam-block-title";
    const summary = document.createElement("p");
    summary.id = "spam-block-summary";
    summary.className = "hint";
    const warning = document.createElement("p");
    warning.id = "spam-block-warning";
    warning.className = "spam-block-alert";
    warning.hidden = true;

    const checkWrap = document.createElement("label");
    checkWrap.id = "spam-block-check-wrap";
    checkWrap.className = "check spam-block-check";
    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    checkbox.id = "spam-block-also";
    const checkText = document.createElement("span");
    checkText.id = "spam-block-also-label";
    checkWrap.append(checkbox, checkText);

    const readerNote = document.createElement("p");
    readerNote.id = "spam-block-reader-note";
    readerNote.className = "hint";
    readerNote.hidden = true;

    const preview = document.createElement("div");
    preview.id = "spam-block-preview";
    preview.className = "spam-block-preview";
    preview.hidden = true;
    const previewAddr = document.createElement("p");
    previewAddr.id = "spam-block-preview-address";
    previewAddr.className = "spam-block-address";
    const previewScope = document.createElement("p");
    previewScope.id = "spam-block-preview-scope";
    previewScope.className = "hint";
    const previewDetail = document.createElement("p");
    previewDetail.id = "spam-block-preview-detail";
    previewDetail.className = "hint";
    preview.append(previewAddr, previewScope, previewDetail);

    const status = document.createElement("p");
    status.id = "spam-block-status";
    status.className = "hint error";
    status.setAttribute("role", "alert");

    const row = document.createElement("div");
    row.className = "row";
    const grant = document.createElement("button");
    grant.type = "button";
    grant.className = "ghost";
    grant.id = "spam-block-grant";
    grant.textContent = "Grant rules access";
    grant.hidden = true;
    const confirm = document.createElement("button");
    confirm.type = "submit";
    confirm.className = "primary";
    confirm.id = "spam-block-confirm";
    const cancel = document.createElement("button");
    cancel.type = "button";
    cancel.className = "ghost";
    cancel.id = "spam-block-cancel";
    cancel.textContent = "Cancel";
    row.append(confirm, grant, cancel);

    form.append(title, summary, warning, checkWrap, readerNote, preview, status, row);
    dialog.appendChild(form);
    document.body.appendChild(dialog);
    wireDialogEvents();
    return dialog;
  }

  function paintDialog() {
    const s = dialogSession;
    if (!s) return;
    const account = findAccount(s.accountId);
    const backend = rulesBackend(account);
    const title = el("spam-block-title");
    const summary = el("spam-block-summary");
    const warning = el("spam-block-warning");
    const checkWrap = el("spam-block-check-wrap");
    const checkbox = el("spam-block-also");
    const checkLabel = el("spam-block-also-label");
    const readerNote = el("spam-block-reader-note");
    const preview = el("spam-block-preview");
    const previewAddr = el("spam-block-preview-address");
    const previewScope = el("spam-block-preview-scope");
    const previewDetail = el("spam-block-preview-detail");
    const status = el("spam-block-status");
    const grantBtn = el("spam-block-grant");
    const confirmBtn = el("spam-block-confirm");
    const cancelBtn = el("spam-block-cancel");

    const busy = !!s.busy;
    if (status) status.textContent = s.error || "";
    if (grantBtn) {
      grantBtn.hidden = !s.needsGrant;
      grantBtn.disabled = busy;
      grantBtn.classList.add("spam-block-icon-btn");
      setButtonIconLabel(grantBtn, keyIcon(14), "Grant rules access");
    }
    if (confirmBtn) confirmBtn.disabled = busy;
    if (cancelBtn) cancelBtn.disabled = busy;

    if (s.mode === "spam") {
      if (title) title.textContent = "Mark as spam";
      const junk = findJunkFolder(account);
      const isImapNoJunk = !isGmailApi(account) && !junk;
      if (summary) {
        if (isGmailApi(account)) {
          summary.textContent = `Move to Spam (${accountDisplayLabel(account)}).`;
        } else if (junk) {
          summary.textContent = `Move to ${junk.name || junk.id} (${accountDisplayLabel(account)}).`;
        } else {
          summary.textContent = `Account: ${accountDisplayLabel(account)}`;
        }
      }
      if (warning) {
        warning.hidden = !isImapNoJunk;
        warning.textContent = isImapNoJunk ? NO_JUNK_FOLDER_MESSAGE : "";
      }
      const readerOnly = isReaderWindow();
      const canOfferBlock = !readerOnly;
      if (checkWrap) checkWrap.hidden = !canOfferBlock;
      if (readerNote) {
        readerNote.hidden = !readerOnly;
        readerNote.textContent = readerOnly ? "Switch to the main window to block senders." : "";
      }
      if (canOfferBlock && checkbox && checkLabel) {
        const selfBlocked = !!(s.senderEmail && isSelfBlock(s.senderEmail, accountList()));
        const missingAddr = !s.senderEmail;
        const noImapTargets = backend === "imap" && !junk && !findTrashFolder(account);
        const disableReason = missingAddr
          ? "No valid sender address."
          : selfBlocked
            ? SELF_BLOCK_MESSAGE
            : noImapTargets
              ? NO_JUNK_OR_TRASH_MESSAGE
              : "";
        checkbox.disabled = busy || !!disableReason;
        if (disableReason) {
          checkbox.checked = false;
          s.alsoBlock = false;
        }
        checkLabel.textContent = s.senderEmail
          ? `Also block future mail from ${s.senderEmail}`
          : "Also block future mail from this sender";
        if (disableReason && warning) {
          warning.hidden = false;
          warning.textContent = isImapNoJunk ? `${NO_JUNK_FOLDER_MESSAGE} ${disableReason}` : disableReason;
        }
      }
      const showPreview = !!(s.alsoBlock && s.senderEmail && !isReaderWindow());
      if (preview) preview.hidden = !showPreview;
      if (showPreview) {
        if (previewAddr) previewAddr.textContent = `Block sender: ${s.senderEmail}`;
        if (previewScope) previewScope.textContent = `${accountDisplayLabel(account)} · ${blockScopeDescription(backend, account, null)}`;
        if (previewDetail) previewDetail.textContent = blockPreviewDetail(backend, account);
      }
      if (confirmBtn) {
        confirmBtn.classList.add("spam-block-icon-btn");
        const blockOnly = isImapNoJunk && s.alsoBlock;
        setButtonIconLabel(
          confirmBtn,
          blockOnly ? banIcon(14) : shieldIcon(14),
          blockOnly ? "Block future mail" : "Mark as spam"
        );
      }
      return;
    }

    // mode === "block"
    if (title) title.textContent = "Block sender";
    if (summary) summary.textContent = `Block future mail on ${accountDisplayLabel(account)}.`;
    if (warning) {
      warning.hidden = true;
      warning.textContent = "";
    }
    if (checkWrap) checkWrap.hidden = true;
    if (readerNote) readerNote.hidden = true;
    if (preview) preview.hidden = false;
    if (previewAddr) previewAddr.textContent = `Block sender: ${s.senderEmail}`;
    if (previewScope) previewScope.textContent = `${accountDisplayLabel(account)} · ${blockScopeDescription(backend, account, null)}`;
    if (previewDetail) previewDetail.textContent = blockPreviewDetail(backend, account);
    if (confirmBtn) {
      confirmBtn.classList.add("spam-block-icon-btn");
      setButtonIconLabel(confirmBtn, banIcon(14), "Block sender");
    }
  }

  function closeSpamBlockDialog(expectedSession) {
    if (expectedSession !== undefined && dialogSession !== expectedSession) return;
    const dialog = el("spam-block-dialog");
    dialogSession = null;
    if (!dialog) return;
    const motion = typeof window !== "undefined" ? window.morrowMotion : null;
    if (host?.closeDialog) host.closeDialog("spam-block-dialog");
    else if (motion?.closeModal) void motion.closeModal(dialog);
    else if (dialog.open) dialog.close();
  }

  async function submitSpamBlockDialog(event) {
    if (event) event.preventDefault();
    if (!dialogSession || dialogSession.busy) return;
    const s = dialogSession;
    const account = findAccount(s.accountId);
    if (!account) {
      s.error = "That mailbox is no longer connected.";
      paintDialog();
      return;
    }
    s.busy = true;
    s.error = "";
    s.needsGrant = false;
    paintDialog();

    try {
      assertSessionConnection(s);

      if (s.mode === "block") {
        const res = await saveBlockSenderRule(account, s.senderEmail);
        if (dialogSession !== s) return;
        const onSuccess = s.onSuccess;
        closeSpamBlockDialog(s);
        const msg = res.deduplicated
          ? `${res.addr} is already blocked for ${accountDisplayLabel(account)}.`
          : `Blocked ${res.addr} for ${accountDisplayLabel(account)}.`;
        host?.showStatus?.(msg, false);
        let reloaded = false;
        if (typeof onSuccess === "function") {
          reloaded = (await onSuccess(msg)) === true;
        }
        if (!reloaded && isBlockedPaneActive()) await loadBlockedSenders();
        return;
      }

      // mode === "spam"
      const junk = findJunkFolder(account);
      const isImapNoJunk = !isGmailApi(account) && !junk;
      let moveError = null;
      let moved = false;

      if (!isImapNoJunk || !s.alsoBlock) {
        try {
          await performMarkAsSpam(s.email);
          moved = true;
        } catch (error) {
          moveError = error;
        }
        if (dialogSession !== s) return;
      }

      if (moveError && !s.alsoBlock) {
        s.error = moveError.message || String(moveError);
        host?.showStatus?.(s.error, true);
        paintDialog();
        return;
      }

      if (s.alsoBlock) {
        try {
          const res = await saveBlockSenderRule(account, s.senderEmail);
          if (dialogSession !== s) return;
          if (moved) {
            closeSpamBlockDialog(s);
            const msg = res.deduplicated
              ? `Marked as spam. ${res.addr} was already blocked.`
              : `Marked as spam and blocked future mail from ${res.addr}.`;
            host?.showStatus?.(msg, false);
          } else if (isImapNoJunk && !moveError) {
            closeSpamBlockDialog(s);
            host?.showStatus?.(
              `Blocked ${res.addr}. Message stayed in place (no Spam or Junk folder).`,
              false
            );
          } else {
            const moveMsg = moveError?.message || String(moveError || "Could not mark message as spam.");
            const blockMsg = res.deduplicated
              ? `${res.addr} was already blocked`
              : `Blocked future mail from ${res.addr}`;
            s.error = `${blockMsg}, but marking as spam failed: ${moveMsg}`;
            host?.showStatus?.(s.error, true);
            paintDialog();
          }
          if (isBlockedPaneActive()) await loadBlockedSenders();
          return;
        } catch (blockError) {
          if (dialogSession !== s) return;
          const code = blockError?.code || "";
          const blockMsg = blockError.message || String(blockError);
          s.needsGrant = code === "scope_missing";
          if (moved) {
            s.error = `Marked as spam, but blocking failed: ${blockMsg}`;
            s.mode = "block"; // message already moved; keep grant/retry scoped to blocking
          } else if (moveError) {
            const moveMsg = moveError.message || String(moveError);
            s.error = `Marking as spam failed: ${moveMsg}. Blocking also failed: ${blockMsg}`;
            host?.showStatus?.(s.error, true);
          } else {
            s.error = blockMsg;
          }
          paintDialog();
          return;
        }
      }

      if (dialogSession !== s) return;
      closeSpamBlockDialog(s);
    } catch (error) {
      if (dialogSession !== s) return;
      s.needsGrant = error?.code === "scope_missing";
      s.error = error.message || String(error);
      paintDialog();
    } finally {
      s.busy = false;
      if (dialogSession === s) paintDialog();
    }
  }

  function grantApiOutcome(saved, successMessage, fallback) {
    if (saved && saved.api === true) return { ok: true, message: successMessage };
    const message = saved && typeof saved.message === "string" && saved.message.trim()
      ? saved.message.trim()
      : fallback;
    return { ok: false, message: message || "The provider did not return the required grant." };
  }

  async function grantFromDialog() {
    if (!dialogSession || dialogSession.busy) return;
    const s = dialogSession;
    const account = findAccount(s.accountId);
    if (!account) return;
    s.busy = true;
    s.error = "Waiting for browser permission grant…";
    paintDialog();
    try {
      const saved = await host.call("mail:grantRules", { accountId: account.id });
      if (dialogSession !== s) return;
      const outcome = grantApiOutcome(
        saved,
        "Permission granted. Click confirm to save.",
        "Rules permission required."
      );
      if (!outcome.ok) {
        s.needsGrant = true;
        s.error = outcome.message;
        return;
      }
      s.needsGrant = false;
      s.error = outcome.message;
    } catch (error) {
      if (dialogSession !== s) return;
      s.needsGrant = true;
      s.error = error.message || String(error);
    } finally {
      s.busy = false;
      if (dialogSession === s) paintDialog();
    }
  }

  function openMarkAsSpamDialog(email, context) {
    if (!email) return;
    const account = findAccount(email.accountId);
    const elig = spamEligibility(email, account);
    if (!elig.allowed) {
      host?.showStatus?.(elig.reason, true);
      return;
    }
    const dialog = ensureDialogElement();
    if (!dialog) return;
    dialogSession = {
      mode: "spam",
      email,
      accountId: email.accountId,
      senderEmail: extractSenderAddress(email),
      alsoBlock: false,
      busy: false,
      error: "",
      needsGrant: false,
      contextCurrent: context?.current || null,
      connectionProof: currentAccountProof(email.accountId),
    };
    const checkbox = el("spam-block-also");
    if (checkbox) checkbox.checked = false;
    paintDialog();
    const motion = typeof window !== "undefined" ? window.morrowMotion : null;
    if (host?.openDialog) host.openDialog("spam-block-dialog");
    else if (motion?.openModal) motion.openModal(dialog);
    else if (!dialog.open) dialog.showModal();
  }

  function openBlockSenderDialog(account, rawAddr, options = {}) {
    if (!account) {
      host?.showStatus?.("Connect a mailbox first.", true);
      return;
    }
    const addr = normalizeBareEmail(rawAddr);
    if (!addr) {
      host?.showStatus?.(INVALID_EMAIL_MESSAGE, true);
      return;
    }
    if (isSelfBlock(addr, accountList())) {
      host?.showStatus?.(SELF_BLOCK_MESSAGE, true);
      return;
    }
    const dialog = ensureDialogElement();
    if (!dialog) return;
    dialogSession = {
      mode: "block",
      accountId: account.id,
      senderEmail: addr,
      alsoBlock: true,
      busy: false,
      error: "",
      needsGrant: false,
      contextCurrent: options.contextCurrent || null,
      connectionProof: currentAccountProof(account.id),
      onSuccess: options.onSuccess || null,
    };
    paintDialog();
    const motion = typeof window !== "undefined" ? window.morrowMotion : null;
    if (host?.openDialog) host.openDialog("spam-block-dialog");
    else if (motion?.openModal) motion.openModal(dialog);
    else if (!dialog.open) dialog.showModal();
  }

  function openBlockSenderFromMessage(email, context) {
    if (isReaderWindow()) {
      host?.showStatus?.("Open the main window to block senders.", true);
      return;
    }
    const account = findAccount(email?.accountId);
    const elig = blockEligibility(email, account);
    if (!elig.allowed) {
      host?.showStatus?.(elig.reason, true);
      return;
    }
    openBlockSenderDialog(account, elig.addr, { contextCurrent: context?.current || null });
  }

  function isBlockedPaneActive() {
    const pane = el("brain-blocked");
    return !!(pane && !pane.hidden);
  }

  function setBlockedStatus(text, isError = false) {
    const node = el("blocked-senders-status");
    if (!node) return;
    node.textContent = text || "";
    node.classList.toggle("error", !!isError);
  }

  function filteredBlockedRows() {
    const query = String(blockedState.query || "").trim().toLowerCase();
    const accountFilter = String(blockedState.filterAccountId || "");
    return blockedState.rows.filter(row => {
      if (accountFilter && row.account.id !== accountFilter) return false;
      if (!query) return true;
      const hay = `${row.senderEmail} ${accountDisplayLabel(row.account)} ${row.account.email || ""}`.toLowerCase();
      return hay.includes(query);
    });
  }

  function paintBlockedSenders() {
    const accounts = accountList();
    const filterSelect = el("blocked-senders-account-filter");
    const addSelect = el("blocked-sender-add-account");
    const grantsBox = el("blocked-senders-grants");
    const list = el("blocked-senders-list");
    const addEmail = el("blocked-sender-add-email");
    const addSubmit = el("blocked-sender-add-submit");

    if (filterSelect) {
      const current = blockedState.filterAccountId;
      filterSelect.replaceChildren();
      const allOpt = document.createElement("option");
      allOpt.value = "";
      allOpt.textContent = "All connected accounts";
      filterSelect.appendChild(allOpt);
      for (const acc of accounts) {
        const opt = document.createElement("option");
        opt.value = acc.id;
        opt.textContent = accountDisplayLabel(acc);
        filterSelect.appendChild(opt);
      }
      filterSelect.value = accounts.some(a => a.id === current) ? current : "";
      blockedState.filterAccountId = filterSelect.value;
    }

    if (addSelect) {
      const currentAdd = blockedState.addAccountId || blockedState.filterAccountId || (accounts[0]?.id || "");
      addSelect.replaceChildren();
      for (const acc of accounts) {
        const opt = document.createElement("option");
        opt.value = acc.id;
        opt.textContent = accountDisplayLabel(acc);
        addSelect.appendChild(opt);
      }
      addSelect.value = accounts.some(a => a.id === currentAdd) ? currentAdd : (accounts[0]?.id || "");
      blockedState.addAccountId = addSelect.value;
      addSelect.disabled = !accounts.length;
    }
    if (addEmail) addEmail.disabled = !accounts.length;
    if (addSubmit) addSubmit.disabled = !accounts.length;

    if (grantsBox) {
      grantsBox.replaceChildren();
      grantsBox.hidden = blockedState.grantMissing.length === 0;
      for (const item of blockedState.grantMissing) {
        const row = document.createElement("div");
        row.className = "blocked-grant-row";
        const msg = document.createElement("p");
        msg.className = "hint";
        msg.textContent = `${accountDisplayLabel(item.account)}: ${item.message || "Grant rules access to manage blocked senders."}`;
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "ghost spam-block-icon-btn";
        setButtonIconLabel(btn, keyIcon(14), item.backend === "microsoft" ? "Grant Outlook rules" : "Grant Gmail filters");
        btn.addEventListener("click", () => {
          grantAccountRules(item.account).catch(err => setBlockedStatus(err.message || String(err), true));
        });
        row.append(msg, btn);
        grantsBox.appendChild(row);
      }
    }

    if (!list) return;
    const hadPending = !!list.querySelector(".body-pending");
    list.replaceChildren();

    if (!accounts.length) {
      const p = document.createElement("p");
      p.className = "hint";
      p.textContent = "Connect an account first.";
      list.appendChild(p);
      return;
    }
    if (blockedState.loading && !blockedState.rows.length) {
      const pending = document.createElement("div");
      pending.className = "body-pending";
      pending.setAttribute("role", "status");
      const spin = document.createElement("div");
      spin.className = "page-busy-spin";
      spin.setAttribute("aria-hidden", "true");
      const p = document.createElement("p");
      p.className = "body-pending-label";
      p.textContent = "Loading blocked senders…";
      pending.append(spin, p);
      list.appendChild(pending);
      return;
    }

    const rows = filteredBlockedRows();
    if (!rows.length) {
      const p = document.createElement("p");
      p.className = "hint";
      p.textContent = blockedState.rows.length
        ? "No blocked senders match your filter."
        : "No blocked senders yet.";
      list.appendChild(p);
      return;
    }

    for (const row of rows) {
      const item = document.createElement("div");
      item.className = "blocked-sender-row";
      item.dataset.accountId = row.account.id;
      item.dataset.ruleId = row.rule.id;

      const info = document.createElement("div");
      info.className = "blocked-sender-info";

      const addr = document.createElement("strong");
      addr.className = "blocked-sender-email";
      addr.textContent = row.senderEmail;

      const meta = document.createElement("div");
      meta.className = "blocked-sender-meta";

      const accBadge = document.createElement("span");
      accBadge.className = "blocked-account-badge";
      accBadge.textContent = accountDisplayLabel(row.account);

      const scopeBadge = document.createElement("span");
      scopeBadge.className = "blocked-scope-badge";
      scopeBadge.textContent = row.scopeLabel;

      meta.append(accBadge, scopeBadge);
      info.append(addr, meta);

      const key = `${row.account.id}:${row.rule.id}`;
      const unblockBtn = document.createElement("button");
      unblockBtn.type = "button";
      unblockBtn.className = "ghost spam-block-icon-btn";
      unblockBtn.dataset.action = "unblock";
      setButtonIconLabel(unblockBtn, closeIcon(13), unblockBusy.has(key) ? "Unblocking…" : "Unblock");
      unblockBtn.disabled = unblockBusy.has(key);
      unblockBtn.setAttribute("aria-label", `Unblock ${row.senderEmail} on ${accountDisplayLabel(row.account)}`);
      unblockBtn.addEventListener("click", () => {
        unblockSenderRow(row).catch(err => setBlockedStatus(err.message || String(err), true));
      });

      item.append(info, unblockBtn);
      list.appendChild(item);
    }
    if (hadPending && typeof window !== "undefined") {
      window.morrowMotion?.swapContent?.(list);
    }
  }

  async function grantAccountRules(account) {
    setBlockedStatus(`Waiting for browser permission for ${accountDisplayLabel(account)}…`, false);
    const saved = await host.call("mail:grantRules", { accountId: account.id });
    const outcome = grantApiOutcome(
      saved,
      `Granted rules access for ${accountDisplayLabel(account)}.`,
      "Inbox rules need a provider grant."
    );
    if (!outcome.ok) throw new Error(outcome.message);
    setBlockedStatus(outcome.message, false);
    await loadBlockedSenders();
  }

  async function unblockSenderRow(row) {
    const key = `${row.account.id}:${row.rule.id}`;
    if (unblockBusy.has(key)) return;
    unblockBusy.add(key);
    paintBlockedSenders();
    try {
      await host.call("mail:deleteInboxRule", {
        accountId: row.account.id,
        ruleId: row.rule.id,
      });
      blockedState.rows = blockedState.rows.filter(r => !(r.account.id === row.account.id && r.rule.id === row.rule.id));
      setBlockedStatus(`Unblocked ${row.senderEmail} for ${accountDisplayLabel(row.account)}.`, false);
      await loadBlockedSenders();
    } finally {
      unblockBusy.delete(key);
      paintBlockedSenders();
    }
  }

  async function loadBlockedSenders() {
    const gen = ++blockedLoadGen;
    const accounts = accountList();
    const refreshBtn = el("blocked-senders-refresh");
    blockedState.loading = true;
    if (refreshBtn) {
      refreshBtn.classList.add("is-loading");
      refreshBtn.setAttribute("aria-busy", "true");
    }
    paintBlockedSenders();
    if (!accounts.length) {
      blockedState.loading = false;
      if (refreshBtn) {
        refreshBtn.classList.remove("is-loading");
        refreshBtn.setAttribute("aria-busy", "false");
      }
      blockedState.rows = [];
      blockedState.grantMissing = [];
      blockedState.errors = [];
      paintBlockedSenders();
      return;
    }

    const results = await Promise.allSettled(
      accounts.map(account => host.call("mail:listInboxRules", { accountId: account.id }).then(data => ({ account, data })))
    );
    if (gen !== blockedLoadGen) return;
    if (refreshBtn) {
      refreshBtn.classList.remove("is-loading");
      refreshBtn.setAttribute("aria-busy", "false");
    }

    const rows = [];
    const grantMissing = [];
    const errors = [];

    for (let i = 0; i < results.length; i += 1) {
      const account = accounts[i];
      const settled = results[i];
      if (settled.status !== "fulfilled") {
        errors.push(`${accountDisplayLabel(account)}: ${settled.reason?.message || String(settled.reason)}`);
        continue;
      }
      const data = settled.value.data || {};
      const backend = data.backend || rulesBackend(account);
      if (data.api === false) {
        if (backend === "gmail" || backend === "microsoft") {
          grantMissing.push({ account, backend, message: data.message || "" });
        } else if (data.message) {
          errors.push(`${accountDisplayLabel(account)}: ${data.message}`);
        }
        continue;
      }
      for (const rule of Array.isArray(data.rules) ? data.rules : []) {
        if (!rule || rule.kind !== "block_sender") continue;
        const senderEmail = normalizeBareEmail(rule.blockedSender || rule.match?.from);
        if (!senderEmail) continue;
        rows.push({
          account,
          backend,
          rule,
          senderEmail,
          scopeLabel: blockScopeDescription(backend, account, rule),
        });
      }
    }

    rows.sort((a, b) => a.senderEmail.localeCompare(b.senderEmail) || accountDisplayLabel(a.account).localeCompare(accountDisplayLabel(b.account)));
    blockedState.loading = false;
    blockedState.rows = rows;
    blockedState.grantMissing = grantMissing;
    blockedState.errors = errors;
    if (errors.length) setBlockedStatus(errors.join(" "), true);
    paintBlockedSenders();
  }

  function submitManualAdd(event) {
    event.preventDefault();
    const accSelect = el("blocked-sender-add-account");
    const emailInput = el("blocked-sender-add-email");
    const account = findAccount(accSelect?.value || blockedState.addAccountId) || accountList()[0];
    if (!account) {
      setBlockedStatus("Connect an account before blocking a sender.", true);
      return;
    }
    const raw = emailInput?.value || "";
    const addr = normalizeBareEmail(raw);
    if (!addr) {
      setBlockedStatus(INVALID_EMAIL_MESSAGE, true);
      emailInput?.focus();
      return;
    }
    if (isSelfBlock(addr, accountList())) {
      setBlockedStatus(SELF_BLOCK_MESSAGE, true);
      emailInput?.focus();
      return;
    }
    setBlockedStatus("", false);
    openBlockSenderDialog(account, addr, {
      onSuccess: async (msg) => {
        if (emailInput) emailInput.value = "";
        setBlockedStatus(msg, false);
        await loadBlockedSenders();
        return true;
      },
    });
  }

  function appendReaderButtons(bar, email, helpers) {
    if (!bar || !email || !helpers?.readerButton) return;
    const account = findAccount(email.accountId);
    const elig = spamEligibility(email, account);
    if (!elig.allowed) return;
    const spamIconShapes = ["M12 2l8 4v6c0 5.5-3.4 9.7-8 11-4.6-1.3-8-5.5-8-11V6l8-4z", "M12 8v5", "M12 16h.01"];
    const spamIconMeta = { icon: "shield", parts: ["ico-shield-body", "ico-stem", "ico-dot"] };
    if (elig.inSpam) {
      const btn = helpers.readerButton("not-spam", "Not spam", () => performNotSpam(email), helpers.strokeIcon?.(spamIconShapes, undefined, spamIconMeta));
      btn.title = "Move out of Spam to Inbox";
      btn.setAttribute("aria-label", "Not spam");
      bar.appendChild(btn);
      return;
    }
    const btn = helpers.readerButton("mark-spam", "Mark as spam", () => markAsSpamImmediate(email), helpers.strokeIcon?.(spamIconShapes, undefined, spamIconMeta));
    btn.title = "Mark as spam";
    btn.setAttribute("aria-label", "Mark as spam");
    bar.appendChild(btn);
  }

  function appendOrganizeActions(menu, email, context, helpers) {
    if (!menu || !email || !helpers?.appendMenuAction) return;
    const account = findAccount(email.accountId);
    const elig = spamEligibility(email, account);
    if (elig.inSpam) {
      helpers.appendMenuAction(
        menu,
        "Not spam",
        context.run(rows => performNotSpam(rows[0])),
        elig.allowed ? "" : elig.reason
      );
    } else {
      helpers.appendMenuAction(
        menu,
        "Mark as spam",
        context.run((rows, current) => markAsSpamImmediate(rows[0], { current })),
        elig.allowed ? "" : elig.reason
      );
    }

    if (!isReaderWindow()) {
      const blk = blockEligibility(email, account);
      const item = helpers.appendMenuAction(
        menu,
        "Block sender…",
        context.run((rows, current) => openBlockSenderFromMessage(rows[0], { current })),
        blk.allowed ? "" : blk.reason
      );
      if (blk.allowed) item?.setAttribute("aria-haspopup", "dialog");
    }
  }

  function decorateRuleRow(line, row, openBlockedTab) {
    if (!line || !row || row.kind !== "block_sender") return false;
    const badge = document.createElement("span");
    badge.className = "rule-kind-badge";
    badge.textContent = "Blocked sender";
    const text = line.querySelector("p");
    if (text && text.nextSibling) line.insertBefore(badge, text.nextSibling);
    else line.appendChild(badge);

    const manage = document.createElement("button");
    manage.type = "button";
    manage.className = "ghost spam-block-icon-btn";
    setButtonIconLabel(manage, shieldIcon(14), "Manage in Blocked Senders");
    manage.addEventListener("click", () => {
      if (typeof openBlockedTab === "function") openBlockedTab();
    });
    line.appendChild(manage);
    return true;
  }

  function openBlockedSendersFromSettings() {
    blockedState.filterAccountId = "";
    host?.closeDialog?.("settings");
    if (host?.state?.view !== "brain") host?.openBrain?.("blocked");
    else host?.showBrainPane?.("blocked");
  }

  const wiredDialogs = new WeakSet();
  function wireDialogEvents() {
    const dialog = el("spam-block-dialog");
    const form = el("spam-block-form");
    const cancel = el("spam-block-cancel");
    const grant = el("spam-block-grant");
    const checkbox = el("spam-block-also");
    if (!dialog || !form || wiredDialogs.has(dialog)) return;
    wiredDialogs.add(dialog);
    dialog.addEventListener("cancel", (event) => {
      event.preventDefault();
      event.stopImmediatePropagation?.();
      if (!isDialogBusy()) closeSpamBlockDialog();
    }, true);
    dialog.addEventListener("close", () => {
      if (dialog.open) return;
      dialogSession = null;
      const status = el("spam-block-status");
      if (status) status.textContent = "";
      if (checkbox) checkbox.checked = false;
    });
    form.addEventListener("submit", submitSpamBlockDialog);
    cancel?.addEventListener("click", () => {
      if (!isDialogBusy()) closeSpamBlockDialog();
    });
    grant?.addEventListener("click", grantFromDialog);
    checkbox?.addEventListener("change", () => {
      if (!dialogSession || dialogSession.busy) return;
      dialogSession.alsoBlock = !!checkbox.checked;
      paintDialog();
    });
  }

  let wired = false;
  function wire(bridge) {
    host = bridge || host;
    if (wired) return;
    wired = true;
    ensureDialogElement();
    wireDialogEvents();

    el("blocked-senders-open")?.addEventListener("click", openBlockedSendersFromSettings);
    el("blocked-senders-refresh")?.addEventListener("click", () => {
      setBlockedStatus("", false);
      loadBlockedSenders().catch(err => setBlockedStatus(err.message || String(err), true));
    });
    el("blocked-senders-account-filter")?.addEventListener("change", (e) => {
      blockedState.filterAccountId = e.target.value || "";
      paintBlockedSenders();
    });
    el("blocked-senders-search")?.addEventListener("input", (e) => {
      blockedState.query = e.target.value || "";
      paintBlockedSenders();
    });
    el("blocked-sender-add-account")?.addEventListener("change", (e) => {
      blockedState.addAccountId = e.target.value || "";
    });
    el("blocked-sender-add-form")?.addEventListener("submit", submitManualAdd);
  }

  return {
    NO_JUNK_FOLDER_MESSAGE,
    NO_JUNK_OR_TRASH_MESSAGE,
    SELF_BLOCK_MESSAGE,
    INVALID_EMAIL_MESSAGE,
    SPAM_UNDO_TIMEOUT_MS,
    normalizeBareEmail,
    extractSenderAddress,
    collectSelfEmails,
    isSelfBlock,
    rulesBackend,
    spamEligibility,
    blockEligibility,
    blockScopeDescription,
    removableGmailLabelsForSpam,
    performMarkAsSpam,
    markAsSpamImmediate,
    executeSpamUndo,
    dismissSpamUndoToast,
    getSpamUndoState,
    performNotSpam,
    undoGmailSpam,
    saveBlockSenderRule,
    openMarkAsSpamDialog,
    openBlockSenderDialog,
    openBlockSenderFromMessage,
    loadBlockedSenders,
    paintBlockedSenders,
    openBlockedSendersFromSettings,
    appendReaderButtons,
    appendOrganizeActions,
    decorateRuleRow,
    wire,
  };
});
