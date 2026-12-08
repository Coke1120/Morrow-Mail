/* Local batch recipient parser and preview modal. Paste data stays in Compose. */
(function (root, factory) {
  if (typeof module === "object" && module.exports) {
    module.exports = factory(require("../shared/compose-policy"), require("../shared/recipient-suggest"));
  } else {
    root.morrowComposeRecipientPaste = factory(root.morrowComposePolicy, root.morrowRecipientSuggest);
  }
})(typeof window === "object" ? window : globalThis, function (policy, suggest) {
  "use strict";

  const MAX_CHARS = 64_000;
  const MAX_DETAIL_ROWS = 100;
  const ROLES = { to: "To", cc: "Cc", bcc: "Bcc" };
  const FIELDS = Object.keys(ROLES);
  let refresh = () => {};

  function mailboxKey(mailbox) {
    if (!mailbox || /[<>\p{Cc}\p{Cf}]/u.test(mailbox)) return "";
    const address = mailbox.trim();
    const at = address.lastIndexOf("@");
    const domainPart = at > 0 ? address.slice(at + 1).toLowerCase() : "";
    if (!domainPart) return "";
    if (/[^\x00-\x7f]/.test(domainPart) && /^[a-z0-9.\-\u0080-\u{10ffff}]+$/u.test(domainPart)) {
      try {
        const hostname = new URL("https://" + domainPart).hostname;
        return policy.domain(hostname) ? policy.address(address.slice(0, at + 1) + hostname) : "";
      } catch {
        return "";
      }
    }
    return policy.domain(domainPart) ? policy.address(address) : "";
  }

  function maskComments(text) {
    let malformed = false;
    const header = text.replace(/"(?:[^"\\]|\\.)*"|\((?:[^()\\]|\\.)*\)|["()\\]/g, token => {
      if (token.length === 1) malformed = true;
      return token.startsWith("(") ? " ".repeat(token.length) : token;
    });
    return { header, malformed };
  }

  function extractExistingKeys(fieldValue) {
    const text = String(fieldValue || "");
    const keys = new Set();
    if (!text.trim()) return keys;
    const { header, malformed } = maskComments(text);
    if (!malformed) {
      for (const range of suggest.recipientRanges(header, { trailingComments: true })) {
        const raw = text.slice(range.start, range.end).trim();
        if (!raw) continue;
        const prefix = (range.mailboxEnd === undefined ? header.slice(range.start, range.end) : header.slice(range.start, range.mailboxEnd)).trim();
        const named = /^(?:[^"<>()@:;]|"(?:[^"\\]|\\.)*")*<([^<>]+)>$/.exec(prefix);
        const key = mailboxKey(named ? named[1] : prefix);
        if (key) keys.add(key);
      }
      return keys;
    }
    for (const email of policy.addresses(text)) {
      const key = mailboxKey(email);
      if (key) keys.add(key);
    }
    return keys;
  }

  function unwrapSpreadsheetCell(trimmed) {
    if (!trimmed.includes('""')) return trimmed;
    const match = /^"((?:[^"]|"")+)"$/.exec(trimmed);
    return match ? match[1].replace(/""/g, '"').trim() : trimmed;
  }

  function formatSnippet(raw) {
    const clean = String(raw || "").replace(/\s+/g, " ").trim();
    return clean.length > 100 ? clean.slice(0, 97) + "..." : clean;
  }

  function parseBatch(text, existingFieldValue = "", fieldLabel = "To") {
    const rawText = typeof text === "string" ? text : "";
    if (rawText.length > MAX_CHARS) {
      return {
        error: `Paste up to ${MAX_CHARS.toLocaleString("en-US")} characters at once.`,
        emptyInput: false,
        valid: [],
        duplicates: [],
        invalid: [],
      };
    }
    if (!rawText.trim()) {
      return { error: "", emptyInput: true, valid: [], duplicates: [], invalid: [] };
    }

    const normalized = rawText.replace(/\r\n?/g, "\n");
    const lines = normalized.endsWith("\n") ? normalized.slice(0, -1).split("\n") : normalized.split("\n");
    const existingKeys = extractExistingKeys(existingFieldValue);
    const batchKeys = new Set();
    const valid = [];
    const duplicates = [];
    const invalid = [];

    for (let index = 0; index < lines.length; index += 1) {
      const row = index + 1;
      const trimmed = lines[index].trim();
      if (!trimmed) {
        invalid.push({ row, raw: "", reason: "Empty row" });
        continue;
      }
      if (trimmed.includes("\t")) {
        invalid.push({ row, raw: trimmed, reason: "Multiple columns (paste one column or comma-separated list)" });
        continue;
      }
      const candidate = unwrapSpreadsheetCell(trimmed);
      const { header, malformed } = maskComments(candidate);
      if (malformed || /[\p{Cc}\p{Cf}]/u.test(candidate)) {
        invalid.push({ row, raw: trimmed, reason: "Invalid formatting or unclosed quote" });
        continue;
      }

      let tokensInRow = 0;
      for (const range of suggest.recipientRanges(header, { trailingComments: true })) {
        const token = candidate.slice(range.start, range.end).trim();
        if (!token) continue;
        tokensInRow += 1;
        const prefix = (range.mailboxEnd === undefined ? header.slice(range.start, range.end) : header.slice(range.start, range.mailboxEnd)).trim();
        const named = /^(?:[^"<>()@:;]|"(?:[^"\\]|\\.)*")*<([^<>]+)>$/.exec(prefix);
        const key = mailboxKey(named ? named[1] : prefix);
        if (!key) {
          invalid.push({ row, raw: token, reason: "Invalid email address" });
          continue;
        }
        if (existingKeys.has(key)) {
          duplicates.push({ row, email: key, text: token, reason: "Already in " + fieldLabel });
          continue;
        }
        if (batchKeys.has(key)) {
          duplicates.push({ row, email: key, text: token, reason: "Duplicate in pasted list" });
          continue;
        }
        batchKeys.add(key);
        valid.push({ row, email: key, text: token });
      }
      if (!tokensInRow) {
        invalid.push({ row, raw: trimmed, reason: "No email address found" });
      }
    }

    return { error: "", emptyInput: false, valid, duplicates, invalid };
  }

  function appendRecipients(existingValue, validRows) {
    const existing = String(existingValue || "").trimEnd();
    const added = (validRows || []).map(row => row.text).filter(Boolean).join(", ");
    if (!added) return String(existingValue || "");
    if (!existing) return added;
    const separator = /[;,]$/.test(existing) ? " " : ", ";
    return existing + separator + added;
  }

  function formatSummary(result, fieldLabel) {
    if (result.error) return result.error;
    if (result.emptyInput) return `Paste recipients to preview before adding to ${fieldLabel}.`;
    const parts = [`${result.valid.length} valid`];
    if (result.duplicates.length) {
      parts.push(`${result.duplicates.length} duplicate${result.duplicates.length === 1 ? "" : "s"} skipped`);
    }
    if (result.invalid.length) {
      parts.push(`${result.invalid.length} invalid or empty`);
    }
    if (!result.valid.length) parts.push("nothing ready to add");
    return parts.join(" · ");
  }

  function addSection(container, title, kind, lines) {
    if (!lines.length) return;
    const heading = document.createElement("h3");
    heading.textContent = `${title} (${lines.length})`;
    const list = document.createElement("ul");
    list.className = "recipient-paste-list";
    list.dataset.kind = kind;
    const visible = lines.slice(0, MAX_DETAIL_ROWS);
    for (const line of visible) {
      const item = document.createElement("li");
      item.textContent = line;
      list.append(item);
    }
    if (lines.length > MAX_DETAIL_ROWS) {
      const more = document.createElement("li");
      more.textContent = `…and ${lines.length - MAX_DETAIL_ROWS} more`;
      list.append(more);
    }
    container.append(heading, list);
  }

  function mount({ owner, update, notify }) {
    const get = id => document.getElementById("compose-recipient-paste-" + id);
    const dialog = document.getElementById("compose-recipient-paste");
    const open = get("open");
    if (!dialog || !open) return;
    const compose = document.getElementById("compose");
    const inputs = Object.fromEntries(FIELDS.map(id => [id, document.getElementById("compose-" + id)]));
    const target = get("target");
    const textInput = get("text");
    const status = get("status");
    const preview = get("preview");
    const cancel = get("cancel");
    const confirm = get("confirm");
    const form = get("form");
    let draft = null;
    let parsed = null;

    const current = () => Object.fromEntries(FIELDS.map(id => [id, inputs[id].value]));
    const matches = values => Object.keys(values).every(id => inputs[id].value === values[id]);
    const owns = entry => !!(entry && entry.owner === owner() && matches(entry.values));

    function renderPreview(rawText, oversized = false) {
      const field = ROLES[target.value] ? target.value : "to";
      const label = ROLES[field];
      const existing = draft ? draft.values[field] : inputs[field].value;
      const result = oversized
        ? {
            error: `Paste up to ${MAX_CHARS.toLocaleString("en-US")} characters at once.`,
            emptyInput: false,
            valid: [],
            duplicates: [],
            invalid: [],
          }
        : parseBatch(rawText, existing, label);
      parsed = { field, label, result };
      status.textContent = formatSummary(result, label);
      status.classList.toggle("error", !!result.error || (!result.emptyInput && !result.valid.length));
      confirm.disabled = !!result.error || !result.valid.length;
      confirm.textContent = result.valid.length
        ? `Add ${result.valid.length} to ${label}`
        : "Add recipients";

      preview.replaceChildren();
      if (result.error || result.emptyInput) {
        preview.hidden = true;
        return;
      }
      addSection(
        preview,
        `Ready to add to ${label}`,
        "valid",
        result.valid.map(row => row.text),
      );
      addSection(
        preview,
        "Duplicates skipped",
        "duplicate",
        result.duplicates.map(row => `Row ${row.row}: ${row.email} (${row.reason})`),
      );
      addSection(
        preview,
        "Invalid or empty rows",
        "invalid",
        result.invalid.map(row => (row.raw ? `Row ${row.row}: ${formatSnippet(row.raw)} (${row.reason})` : `Row ${row.row}: ${row.reason}`)),
      );
      preview.hidden = !preview.childNodes.length;
    }

    function clearState() {
      draft = null;
      parsed = null;
      textInput.value = "";
      status.textContent = "";
      status.classList.remove("error");
      preview.replaceChildren();
      preview.hidden = true;
      confirm.disabled = true;
      confirm.textContent = "Add recipients";
    }

    function close(restoreFocus) {
      if (dialog.open) dialog.close();
      clearState();
      if (restoreFocus && !open.disabled && open.isConnected) open.focus();
    }

    refresh = () => {
      if (dialog.open && !owns(draft)) close(false);
      open.disabled = !owner();
    };

    open.addEventListener("click", () => {
      const scope = owner();
      if (!scope) return;
      draft = { owner: scope, values: current() };
      target.value = "to";
      textInput.value = "";
      renderPreview("");
      dialog.showModal();
      textInput.focus();
    });

    target.addEventListener("change", () => {
      if (dialog.open) renderPreview(textInput.value);
    });

    textInput.addEventListener("input", () => {
      if (dialog.open) renderPreview(textInput.value);
    });

    textInput.addEventListener("paste", event => {
      const pasted = event.clipboardData?.getData("text/plain");
      if (typeof pasted !== "string" || !dialog.open) return;
      event.preventDefault();
      const start = textInput.selectionStart ?? textInput.value.length;
      const end = textInput.selectionEnd ?? textInput.value.length;
      const nextLength = textInput.value.length - (end - start) + pasted.length;
      if (nextLength > MAX_CHARS) {
        textInput.value = "";
        renderPreview("", true);
        return;
      }
      if (typeof textInput.setRangeText === "function") textInput.setRangeText(pasted, start, end, "end");
      else textInput.value = textInput.value.slice(0, start) + pasted + textInput.value.slice(end);
      renderPreview(textInput.value);
    });

    cancel.addEventListener("click", () => close(true));
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      close(true);
    });
    dialog.addEventListener("close", () => {
      if (!dialog.open && (draft || textInput.value)) clearState();
    });

    form.addEventListener("submit", event => {
      event.preventDefault();
      if (!dialog.open || !owns(draft)) {
        close(true);
        notify("The draft changed. Open Paste recipients again.", true);
        return;
      }
      const field = parsed?.field || target.value;
      const label = ROLES[field];
      const result = parsed?.result;
      if (!label || !result || result.error || !result.valid.length) return;
      const nextValue = appendRecipients(draft.values[field], result.valid);
      const addedCount = result.valid.length;
      close(true);
      inputs[field].value = nextValue;
      const EventCtor = (typeof window !== "undefined" && window.Event) || globalThis.Event;
      inputs[field].dispatchEvent(new EventCtor("input", { bubbles: true }));
      inputs[field].dispatchEvent(new EventCtor("change", { bubbles: true }));
      update();
      refresh();
      notify(`Added ${addedCount} recipient${addedCount === 1 ? "" : "s"} to ${label}.`);
    });

    compose?.addEventListener("close", () => {
      if (!compose.open && dialog.open) close(false);
      refresh();
    });

    refresh();
  }

  return {
    MAX_CHARS,
    mailboxKey,
    extractExistingKeys,
    parseBatch,
    appendRecipients,
    formatSummary,
    mount,
    refresh: () => refresh(),
  };
});
