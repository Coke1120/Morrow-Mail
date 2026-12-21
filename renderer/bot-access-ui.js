(function (root, factory) {
  "use strict";
  const api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  else root.morrowBotAccessUi = api;
})(globalThis, function () {
  "use strict";

  const MAIL_ACTION_LABELS = {
    "mail.trash": "Move to Trash",
    "mail.archive": "Archive mail",
    "mail.mark_read": "Mark read / unread",
    "mail.send": "Send mail",
  };

  function resolveAccountLabel(accounts, accountId) {
    const id = String(accountId || "").trim();
    if (!id) return "Unknown mailbox";
    const list = Array.isArray(accounts) ? accounts : [];
    const found = list.find(row => row && row.accountId === id);
    if (found) return found.email || found.displayName || id;
    return `Disconnected mailbox (${id})`;
  }

  function formatLocalTime(value, shownWhen) {
    if (!value) return "";
    const date = value instanceof Date ? value : new Date(value);
    if (Number.isNaN(date.getTime())) return String(value);
    if (typeof shownWhen === "function") {
      const formatted = shownWhen(date);
      if (formatted) return formatted;
    }
    return date.toLocaleString();
  }

  function formatMailActionOperation(operation) {
    const key = String(operation || "").trim();
    return MAIL_ACTION_LABELS[key] || key || "Mail change";
  }

  function receiptTone(state) {
    const value = String(state || "").toLowerCase();
    if (/^(sent|confirmed|completed|succeeded|ok|applied)$/.test(value)) return "ok";
    if (/^(failed|error|rejected|blocked|denied|cancelled|canceled)$/.test(value)) return "danger";
    if (/^(pending|queued|unknown|unverified|in_progress|running)$/.test(value)) return "warn";
    return "neutral";
  }

  function appendMetaItem(doc, container, label, value) {
    if (!value) return;
    const item = doc.createElement("span");
    item.setAttribute("class", "bot-receipt-meta-item");
    const strong = doc.createElement("span");
    strong.setAttribute("class", "bot-receipt-meta-label");
    strong.textContent = label + ": ";
    const text = doc.createElement("span");
    text.setAttribute("class", "bot-receipt-meta-value");
    text.textContent = value;
    item.append(strong, text);
    container.append(item);
  }

  function appendIdTag(doc, container, label, id) {
    const raw = String(id || "").trim();
    if (!raw) return;
    const tag = doc.createElement("span");
    tag.setAttribute("class", "bot-receipt-id");
    tag.textContent = `${label}: ${raw}`;
    container.append(tag);
  }

  function paintBotSendReceipts(list, rows, accounts, shownWhen) {
    if (!list || typeof list.replaceChildren !== "function") return;
    const doc = list.ownerDocument || (typeof document !== "undefined" ? document : null);
    if (!doc) return;
    list.replaceChildren();
    const items = Array.isArray(rows) ? rows : [];
    if (!items.length) {
      const empty = doc.createElement("li");
      empty.setAttribute("class", "bot-receipt-empty");
      empty.textContent = "No send receipts.";
      list.append(empty);
      return;
    }
    for (const row of items) {
      const card = doc.createElement("li");
      card.setAttribute("class", "bot-receipt-card");

      const head = doc.createElement("div");
      head.setAttribute("class", "bot-receipt-head");
      const title = doc.createElement("strong");
      title.setAttribute("class", "bot-receipt-title");
      title.textContent = (row.subject && String(row.subject).trim()) || "(No subject)";
      const badge = doc.createElement("span");
      const stateText = String(row.state || "unknown");
      badge.setAttribute("class", `bot-receipt-badge is-${receiptTone(stateText)}`);
      badge.setAttribute("data-state", stateText.toLowerCase());
      badge.textContent = stateText;
      head.append(title, badge);
      card.append(head);

      const details = doc.createElement("div");
      details.setAttribute("class", "bot-receipt-details");
      const to = row.recipientSummary && Array.isArray(row.recipientSummary.to)
        ? row.recipientSummary.to.filter(Boolean).join(", ")
        : "";
      appendMetaItem(doc, details, "To", to || "Recipient summary unavailable");
      appendMetaItem(doc, details, "Mailbox", resolveAccountLabel(accounts, row.accountId));
      const when = formatLocalTime(row.finishedAt || row.claimedAt, shownWhen);
      if (when) {
        appendMetaItem(doc, details, row.finishedAt ? "Completed" : "Queued", when);
      }
      card.append(details);

      if (row.warning) {
        const warning = doc.createElement("p");
        warning.setAttribute("class", "bot-receipt-warning");
        warning.textContent = String(row.warning);
        card.append(warning);
      }

      if (row.auditId) {
        const tags = doc.createElement("div");
        tags.setAttribute("class", "bot-receipt-tags");
        appendIdTag(doc, tags, "Audit ID", row.auditId);
        card.append(tags);
      }

      list.append(card);
    }
  }

  function paintBotMailActionReceipts(list, rows, available, accounts, shownWhen) {
    if (!list || typeof list.replaceChildren !== "function") return;
    const doc = list.ownerDocument || (typeof document !== "undefined" ? document : null);
    if (!doc) return;
    list.replaceChildren();
    const items = Array.isArray(rows) ? rows : [];
    if (!items.length) {
      const empty = doc.createElement("li");
      empty.setAttribute("class", "bot-receipt-empty");
      empty.textContent = available !== false
        ? "No bot mail changes."
        : "Mail change receipts are unavailable. New bot mail changes are blocked until storage is repaired.";
      list.append(empty);
      return;
    }
    for (const row of items) {
      const card = doc.createElement("li");
      card.setAttribute("class", "bot-receipt-card");

      const head = doc.createElement("div");
      head.setAttribute("class", "bot-receipt-head");
      const titleGroup = doc.createElement("div");
      titleGroup.setAttribute("class", "bot-receipt-title-group");
      const title = doc.createElement("strong");
      title.setAttribute("class", "bot-receipt-title");
      title.textContent = formatMailActionOperation(row.operation);
      titleGroup.append(title);
      if (row.operation) {
        const opCode = doc.createElement("span");
        opCode.setAttribute("class", "bot-receipt-op");
        opCode.textContent = String(row.operation);
        titleGroup.append(opCode);
      }
      const badge = doc.createElement("span");
      const stateText = String(row.state || "unknown");
      badge.setAttribute("class", `bot-receipt-badge is-${receiptTone(stateText)}`);
      badge.setAttribute("data-state", stateText.toLowerCase());
      badge.textContent = stateText;
      head.append(titleGroup, badge);
      card.append(head);

      const details = doc.createElement("div");
      details.setAttribute("class", "bot-receipt-details");
      appendMetaItem(doc, details, "Mailbox", resolveAccountLabel(accounts, row.accountId));
      const when = formatLocalTime(row.finishedAt || row.claimedAt || row.updatedAt || row.createdAt, shownWhen);
      if (when) {
        appendMetaItem(doc, details, row.finishedAt ? "Completed" : "Recorded", when);
      }
      card.append(details);

      if (row.undoOpId) {
        const note = doc.createElement("p");
        note.setAttribute("class", "bot-receipt-note");
        note.textContent = "Undo available in Mail while this operation remains valid.";
        card.append(note);
      }

      if (row.requestId || row.messageId) {
        const tags = doc.createElement("div");
        tags.setAttribute("class", "bot-receipt-tags");
        appendIdTag(doc, tags, "Request", row.requestId);
        appendIdTag(doc, tags, "Message", row.messageId);
        card.append(tags);
      }

      list.append(card);
    }
  }

  function setStepState(doc, stepNum, tone, badgeText, detailText, actionLabel, actionDisabled) {
    const step = doc.getElementById(`bot-qc-step-${stepNum}`);
    const badge = doc.getElementById(`bot-qc-step-${stepNum}-state`);
    const detail = doc.getElementById(`bot-qc-step-${stepNum}-detail`);
    const action = doc.getElementById(`bot-qc-step-${stepNum}-action`);
    if (step) step.setAttribute("data-state", tone);
    if (badge) {
      badge.setAttribute("class", `bot-qc-badge is-${tone}`);
      badge.textContent = badgeText;
    }
    if (detail) detail.textContent = detailText;
    if (action) {
      action.textContent = actionLabel;
      action.disabled = Boolean(actionDisabled);
    }
  }

  function paintBotQuickConnect(doc, opts) {
    if (!doc || typeof doc.getElementById !== "function") return;
    const card = doc.getElementById("bot-quick-connect");
    if (!card) return;
    const access = (opts && opts.access) || {};
    const grants = Array.isArray(access.grants) ? access.grants : [];
    const liveGrants = grants.filter(g => g && g.live);
    const selectedId = (opts && opts.selectedId) || "";
    const selectedGrant = grants.find(g => g && g.clientId === selectedId) || liveGrants[0] || null;
    const hasLive = liveGrants.length > 0;
    const enabled = access.enabled === true;
    const listen = access.listen || {};
    const listening = Boolean(listen.listening);
    const portConflict = listen.error === "port_in_use";
    const configReady = Boolean(opts && opts.configReady);
    const tokenPath = String((opts && opts.tokenPath) || "").trim();

    // Step 1: Bot selection / creation
    if (hasLive) {
      const botName = selectedGrant && selectedGrant.live ? selectedGrant.label : liveGrants[0].label;
      setStepState(
        doc,
        1,
        "ok",
        "Done",
        liveGrants.length === 1 ? `Active: ${botName}` : `${liveGrants.length} active · ${botName}`,
        "Manage bots",
        false,
      );
    } else {
      setStepState(
        doc,
        1,
        "pending",
        "Step 1",
        grants.length ? "No active bot (existing bots expired or revoked)." : "Create a bot with scoped mailboxes.",
        "Create bot",
        false,
      );
    }

    // Step 2: Local 127.0.0.1:47831 bridge
    if (listening) {
      setStepState(
        doc,
        2,
        "ok",
        "Listening",
        `${listen.address || "127.0.0.1"}:${listen.port || 47831} ready`,
        "Turn off bridge",
        false,
      );
    } else if (portConflict) {
      setStepState(
        doc,
        2,
        "warn",
        "Port conflict",
        "Port 47831 is in use by another app.",
        "Retry listener",
        false,
      );
    } else if (enabled) {
      setStepState(
        doc,
        2,
        "warn",
        "Starting",
        "Bridge is on but not listening yet.",
        "Turn off bridge",
        false,
      );
    } else {
      setStepState(
        doc,
        2,
        "pending",
        "Off",
        hasLive ? "Local 127.0.0.1:47831 bridge is off." : "Create an active bot first.",
        "Turn on bridge",
        !hasLive,
      );
    }

    // Step 3: Private token path & MCP JSON
    if (configReady) {
      setStepState(
        doc,
        3,
        "ok",
        "Ready",
        "MCP JSON ready to copy (secret never embedded).",
        "Copy MCP JSON",
        false,
      );
    } else if (!hasLive || (selectedGrant && !selectedGrant.live)) {
      setStepState(
        doc,
        3,
        "pending",
        "Step 3",
        "Select an active bot to build MCP JSON.",
        "Configure MCP",
        false,
      );
    } else if (!tokenPath) {
      setStepState(
        doc,
        3,
        "pending",
        "Needs path",
        "Enter the absolute private token-file path.",
        "Configure MCP",
        false,
      );
    } else {
      setStepState(
        doc,
        3,
        "warn",
        "Check path",
        "Fix the token-file path or adapter option.",
        "Configure MCP",
        false,
      );
    }

    const summary = doc.getElementById("bot-qc-summary");
    if (summary) {
      if (hasLive && listening && configReady) {
        const name = selectedGrant && selectedGrant.live ? selectedGrant.label : liveGrants[0].label;
        summary.textContent = `Ready to connect: ${name} · 127.0.0.1:${listen.port || 47831} listening · MCP JSON valid.`;
        card.setAttribute("data-ready", "true");
      } else if (!hasLive) {
        summary.textContent = "Next: Step 1 — create an active bot for chosen mailboxes.";
        card.setAttribute("data-ready", "false");
      } else if (!listening) {
        summary.textContent = portConflict
          ? "Next: Step 2 — free port 47831 and retry the local bridge."
          : "Next: Step 2 — turn on the local 127.0.0.1:47831 bridge.";
        card.setAttribute("data-ready", "false");
      } else {
        summary.textContent = "Next: Step 3 — enter your private token-file path and copy the MCP JSON.";
        card.setAttribute("data-ready", "false");
      }
    }
  }

  return {
    resolveAccountLabel,
    formatLocalTime,
    formatMailActionOperation,
    paintBotSendReceipts,
    paintBotMailActionReceipts,
    paintBotQuickConnect,
  };
});
