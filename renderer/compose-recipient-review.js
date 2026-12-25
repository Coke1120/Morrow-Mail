(function () {
  "use strict";

  const policy = window.morrowComposePolicy;
  const { recipientRanges } = window.morrowRecipientSuggest;
  const replyRoles = ["To", "Cc"];
  const recipientRoles = [...replyRoles, "Bcc"];
  let baseline = null;
  let preview = null;
  let checked = null;
  let view;

  function normalizeDomain(raw) {
    const candidate = String(raw || "").trim().replace(/^@/, "");
    if (!candidate) return "";
    if (/[^\x00-\x7f]/.test(candidate)) {
      if (!/^[a-z0-9.\-\u0080-\u{10ffff}]+$/iu.test(candidate)) return "";
      const UrlCtor = (typeof window === "object" && window.URL) || globalThis.URL;
      if (typeof UrlCtor !== "function") return "";
      try {
        return policy.domain(new UrlCtor("https://" + candidate).hostname);
      } catch {
        return "";
      }
    }
    return policy.domain(candidate);
  }

  function mailboxKey(mailbox) {
    if (!mailbox || /[<>\p{Cc}\p{Cf}]/u.test(mailbox)) return "";
    const trimmed = mailbox.trim();
    const at = trimmed.lastIndexOf("@");
    if (at <= 0) return "";
    const domain = normalizeDomain(trimmed.slice(at + 1));
    if (!domain) return "";
    return policy.address(trimmed.slice(0, at + 1) + domain);
  }

  function maskComments(text) {
    let malformed = false;
    const header = text.replace(/"(?:[^"\\]|\\.)*"|\((?:[^()\\]|\\.)*\)|["()\\]/g, part => {
      if (part.length === 1) malformed = true;
      return part.startsWith("(") ? " ".repeat(part.length) : part;
    });
    return { header, malformed };
  }

  function readRecipients(text = "") {
    const emails = new Set();
    const unreadable = [];
    for (const { start, end, mailboxEnd } of recipientRanges(text, { trailingComments: true })) {
      const token = text.slice(start, end).trim();
      if (!token) continue;
      if (/[\p{Cc}\p{Cf}]/u.test(token)) {
        unreadable.push(token);
        continue;
      }
      const rawPrefix = mailboxEnd === undefined ? token : text.slice(start, mailboxEnd).trim();
      const { header, malformed } = maskComments(rawPrefix);
      if (malformed) {
        unreadable.push(token);
        continue;
      }
      const prefix = header.trim();
      // Identify the terminal mailbox so an angle address in a quoted name
      // cannot be mistaken for the recipient.
      const named = /^((?:[^"<>]|"(?:[^"\\]|\\.)*")*)<([^<>]+)>$/.exec(prefix);
      let email = "";
      if (named) {
        const unquoted = named[1].replace(/"(?:[^"\\]|\\.)*"/g, " ");
        if (!/(?:^|\s)\S+@\S+\.\S+(?:\s|$)/.test(unquoted) && policy.addresses(unquoted).length === 0) {
          email = mailboxKey(named[2]);
        }
      } else {
        email = mailboxKey(prefix);
      }
      if (email && !/[\p{Cc}\p{Cf}]/u.test(email)) emails.add(email);
      else unreadable.push(token);
    }
    if (!emails.size && !unreadable.length && text.trim()) unreadable.push(text);
    return { emails, unreadable };
  }

  function replyRecipients(payload) {
    const recipients = new Map();
    for (const role of replyRoles) {
      const { emails } = readRecipients(payload[role.toLowerCase()]);
      for (const email of emails) {
        const roles = recipients.get(email) || [];
        roles.push(role);
        recipients.set(email, roles);
      }
    }
    return recipients;
  }

  function captureReply(scope, parties, context, initialBcc) {
    if (baseline) return;
    // Live fields may already contain edits made while identity was resolving.
    reanchorReply(scope, parties, context, initialBcc);
  }

  function reanchorReply(scope, parties, context, currentBcc) {
    const cc = policy.seedRecipients(parties.cc, context.defaultCc, [parties.to, currentBcc], context.selfAddresses);
    baseline = { ...scope, recipients: replyRecipients({ to: parties.to, cc }) };
  }

  function replyChanges(original, current) {
    const rows = [];
    for (const email of new Set([...original.keys(), ...current.keys()])) {
      const before = original.get(email) || [];
      const after = current.get(email) || [];
      const added = after.filter(role => !before.includes(role));
      const removed = before.filter(role => !after.includes(role));
      if (added.length && removed.length) rows.push("Moved · " + removed[0] + " → " + added[0] + " · " + email);
      else if (added.length) rows.push("Added · " + added.join(" and ") + " · " + email);
      else if (removed.length) rows.push("Removed · " + removed.join(" and ") + " · " + email);
    }
    return rows;
  }

  function diffRecipients(currentPayload, nextPayload) {
    return replyChanges(replyRecipients(currentPayload), replyRecipients(nextPayload));
  }

  function paintRows(list, rows) {
    const items = document.createDocumentFragment();
    for (const row of rows) {
      const item = document.createElement("li");
      item.textContent = row;
      items.append(item);
    }
    list.replaceChildren(items);
  }

  function addFindings(title, rows) {
    if (!rows.length) return;
    const heading = document.createElement("h3");
    heading.textContent = title;
    const list = document.createElement("ul");
    paintRows(list, rows);
    view.findings.append(heading, list);
  }

  function clearDomainCheck() {
    checked = null;
    view.input.removeAttribute("aria-invalid");
    view.status.textContent = "";
    view.findings.replaceChildren();
    view.findings.hidden = true;
    view.keep.hidden = true;
    view.acknowledge.checked = false;
  }

  function previewOpen() {
    return preview && view.dialog.open && view.dialog.dataset.closing !== "1";
  }

  function checkDomains() {
    clearDomainCheck();
    const value = view.input.value;
    const text = value.trim();
    if (!text) {
      view.status.textContent = "Enter expected domains to check this preview.";
      return;
    }
    const domains = new Set(text.split(/[\s,;]+/u).filter(Boolean).map(normalizeDomain));
    if (!domains.size || domains.has("")) {
      view.input.setAttribute("aria-invalid", "true");
      view.status.textContent = "Enter valid domains such as example.test, or clear the field to skip the check.";
      checked = { value, invalid: true };
      return checked;
    }

    const outside = [];
    const unreadable = [];
    let matches = 0;
    for (const role of recipientRoles) {
      const recipients = readRecipients(preview.payload[role.toLowerCase()]);
      for (const token of recipients.unreadable) unreadable.push(role + " · " + token);
      for (const email of recipients.emails) {
        const domain = normalizeDomain(email.slice(email.lastIndexOf("@") + 1));
        if (!domain) unreadable.push(role + " · " + email);
        else if (!domains.has(domain)) outside.push(role + " · " + email);
        else matches += 1;
      }
    }

    const hasFindings = outside.length > 0 || unreadable.length > 0;
    addFindings("Outside the expected domains", outside);
    addFindings("Could not check", unreadable);
    view.findings.hidden = !hasFindings;
    view.findings.scrollTop = 0;
    view.keep.hidden = !hasFindings;
    if (hasFindings) view.status.textContent = "Review the findings. Select Keep these recipients to continue, or cancel to edit.";
    else if (matches) view.status.textContent = "All recipient domains match the expected domains.";
    else view.status.textContent = "No recipient addresses to check.";
    checked = { value, hasFindings };
    return checked;
  }

  function bindPreview() {
    const get = suffix => document.getElementById("compose-preview-recipient-" + suffix);
    const panel = get("domains");
    if (!panel) return;
    const keep = get("domains-keep");
    const controls = {
      dialog: document.getElementById("compose-preview"),
      changes: get("changes"),
      changeList: get("changes-list"),
      panel,
      input: get("domains-input"),
      status: get("domains-status"),
      findings: get("domains-findings"),
      keep,
      acknowledge: keep.querySelector("input"),
    };
    controls.input.addEventListener("input", clearDomainCheck);
    get("domains-check").addEventListener("click", () => {
      if (previewOpen()) checkDomains();
    });
    panel.addEventListener("keydown", event => {
      if (event.key !== "Enter" || !(event.metaKey || event.ctrlKey || event.target === controls.acknowledge)) return;
      event.preventDefault();
      event.stopPropagation();
    });
    return controls;
  }

  function open(draft, accountEpoch) {
    view ??= bindPreview();
    if (!view) return;
    close();
    preview = draft;
    view.panel.open = !!view.input.value.trim();
    const { payload } = draft;
    if (!baseline || baseline.session !== draft.session || baseline.accountId !== payload.accountId
        || baseline.sourceMessageId !== payload.sourceMessageId || baseline.accountEpoch !== accountEpoch) return;
    const rows = replyChanges(baseline.recipients, replyRecipients(payload));
    if (!rows.length) return;
    paintRows(view.changeList, rows);
    view.changes.hidden = false;
  }

  function canConfirm(draft) {
    if (!view) return true;
    if (draft !== preview || !previewOpen()) return false;
    const value = view.input.value;
    if (!value.trim()) return true;
    const result = checked?.value === value ? checked : checkDomains();
    if (result.invalid || (result.hasFindings && !view.acknowledge.checked)) {
      view.panel.open = true;
      (result.invalid ? view.input : view.findings).focus();
      return false;
    }
    return true;
  }

  function close() {
    preview = null;
    if (!view) return;
    view.panel.open = false;
    view.changes.hidden = true;
    view.changeList.replaceChildren();
    clearDomainCheck();
  }

  function reset() {
    baseline = null;
    close();
    if (view) view.input.value = "";
  }

  window.morrowComposeRecipientReview = { captureReply, reanchorReply, diffRecipients, paintRows, open, canConfirm, close, reset };
})();
