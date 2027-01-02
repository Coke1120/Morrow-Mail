/* Local batch recipient parser, 3-tier paste router, and preview modal. Paste data stays in Compose. */
(function (root, factory) {
  if (typeof module === "object" && module.exports) {
    module.exports = factory(require("../shared/compose-policy"), require("../shared/recipient-suggest"));
  } else {
    root.morrowComposeRecipientPaste = factory(root.morrowComposePolicy, root.morrowRecipientSuggest);
  }
})(typeof window === "object" ? window : globalThis, function (policy, suggest) {
  "use strict";

  const MAX_CHARS = 64_000;
  const AUTO_MAX_COUNT = 20;
  const PLAIN_SEARCH_MAX_CHARS = 200;
  const MID_TOKEN_MAX_CHARS = 254;
  const MAX_DETAIL_ROWS = 100;
  const SVG_NS = "http://www.w3.org/2000/svg";
  const ROLES = { to: "To", cc: "Cc", bcc: "Bcc" };
  const FIELDS = Object.keys(ROLES);
  const mountedDialogs = new WeakSet();
  let callbacks = { owner: () => "", update: () => {}, notify: () => {} };
  let refresh = () => {};

  function createIcon(kind) {
    const svg = document.createElementNS(SVG_NS, "svg");
    const cls = kind === "valid" ? "ico ico-check"
      : kind === "duplicate" ? "ico ico-copy"
      : kind === "invalid" ? "ico ico-alert"
      : "ico ico-mail";
    svg.setAttribute("class", cls);
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("width", "15");
    svg.setAttribute("height", "15");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "2");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    if (kind === "valid") {
      const p = document.createElementNS(SVG_NS, "path");
      p.setAttribute("class", "ico-p");
      p.setAttribute("d", "M5 13l4 4L19 7");
      svg.append(p);
    } else if (kind === "duplicate") {
      const back = document.createElementNS(SVG_NS, "rect");
      back.setAttribute("class", "ico-p ico-back");
      back.setAttribute("x", "9");
      back.setAttribute("y", "9");
      back.setAttribute("width", "11");
      back.setAttribute("height", "11");
      back.setAttribute("rx", "2");
      const front = document.createElementNS(SVG_NS, "path");
      front.setAttribute("class", "ico-p ico-front");
      front.setAttribute("d", "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1");
      svg.append(back, front);
    } else if (kind === "invalid") {
      const tri = document.createElementNS(SVG_NS, "path");
      tri.setAttribute("class", "ico-p");
      tri.setAttribute("d", "M10.3 3.9L1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z");
      const stem = document.createElementNS(SVG_NS, "path");
      stem.setAttribute("class", "ico-p");
      stem.setAttribute("d", "M12 9v4");
      const dot = document.createElementNS(SVG_NS, "circle");
      dot.setAttribute("class", "ico-p ico-dot");
      dot.setAttribute("cx", "12");
      dot.setAttribute("cy", "17");
      dot.setAttribute("r", "0.7");
      svg.append(tri, stem, dot);
    } else {
      const box = document.createElementNS(SVG_NS, "rect");
      box.setAttribute("class", "ico-p");
      box.setAttribute("x", "3");
      box.setAttribute("y", "5");
      box.setAttribute("width", "18");
      box.setAttribute("height", "14");
      box.setAttribute("rx", "2");
      const flap = document.createElementNS(SVG_NS, "path");
      flap.setAttribute("class", "ico-p ico-flap");
      flap.setAttribute("d", "M3 7l9 6 9-6");
      svg.append(box, flap);
    }
    return svg;
  }

  function mailboxKey(mailbox) {
    if (!mailbox || /[<>\p{Cc}\p{Cf}]/u.test(mailbox)) return "";
    const address = mailbox.trim();
    const at = address.lastIndexOf("@");
    const domainPart = at > 0 ? address.slice(at + 1).toLowerCase() : "";
    if (!domainPart) return "";
    // Compare IDN spellings using the same host mapping as MIME. Only a domain
    // can enter the URL parser, so URL delimiters cannot change its meaning.
    if (/[^\x00-\x7f]/.test(domainPart) && /^[a-z0-9.\-\u0080-\u{10ffff}]+$/u.test(domainPart)) {
      try {
        const UrlCtor = (typeof window === "object" && window.URL) || globalThis.URL;
        const hostname = new UrlCtor("https://" + domainPart).hostname;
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

  function recipientKeyFromRange(header, range) {
    const prefix = (range.mailboxEnd === undefined
      ? header.slice(range.start, range.end)
      : header.slice(range.start, range.mailboxEnd)).trim();
    const named = /^((?:[^"<>]|"(?:[^"\\]|\\.)*")*)<([^<>]+)>$/.exec(prefix);
    if (!named) return mailboxKey(prefix);
    // Allow "@" in unquoted display names (e.g. "Alice @ Corp") without swallowing double addresses.
    const unquoted = named[1].replace(/"(?:[^"\\]|\\.)*"/g, " ");
    if (/(?:^|\s)\S+@\S+\.\S+(?:\s|$)/.test(unquoted) || policy.addresses(unquoted).length > 0) {
      return "";
    }
    return mailboxKey(named[2]);
  }

  function parseRecipientToken(rawToken) {
    const trimmed = String(rawToken || "").trim();
    if (!trimmed) return null;
    const { header, malformed } = maskComments(trimmed);
    if (malformed || /[\p{Cc}\p{Cf}]/u.test(trimmed)) return null;
    let parsed = null;
    for (const range of suggest.recipientRanges(header, { trailingComments: true })) {
      const slice = trimmed.slice(range.start, range.end).trim();
      if (!slice) continue;
      if (parsed) return null;
      const key = recipientKeyFromRange(header, range);
      if (!key) return null;
      parsed = { text: trimmed, email: key };
    }
    return parsed;
  }

  function parseRecipientTokens(value) {
    const text = String(value || "");
    if (!text.trim()) return { chips: [], remainder: "" };
    const chips = [];
    const invalid = [];
    for (const range of suggest.recipientRanges(text, { trailingComments: true })) {
      const raw = text.slice(range.start, range.end).trim();
      if (!raw) continue;
      const parsed = parseRecipientToken(raw);
      if (parsed) chips.push(parsed);
      else invalid.push(raw);
    }
    return { chips, remainder: invalid.join(", ") };
  }

  function extractExistingKeys(fieldValue) {
    const text = String(fieldValue || "");
    const keys = new Set();
    if (!text.trim()) return keys;
    const { chips } = parseRecipientTokens(text);
    for (const chip of chips) keys.add(chip.email);
    if (keys.size) return keys;
    for (const email of policy.addresses(text)) {
      const key = mailboxKey(email);
      if (key) keys.add(key);
    }
    return keys;
  }

  function unwrapSpreadsheetCell(trimmed) {
    const match = /^"((?:[^"]|"")+)"$/.exec(trimmed);
    return match ? match[1].replace(/""/g, '"').trim() : trimmed;
  }

  function stripTrailingBlankLines(text) {
    const normalized = String(text || "").replace(/\r\n?/g, "\n");
    const lines = normalized.split("\n");
    while (lines.length && !lines[lines.length - 1].trim()) lines.pop();
    return lines.join("\n");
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
        invalid.push({ row, raw: trimmed, reason: "Multiple columns (paste one column or comma list)" });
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
        const key = recipientKeyFromRange(header, range);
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
    if (result.emptyInput) return `Paste recipients to add to ${fieldLabel}.`;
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
    heading.append(createIcon(kind), `${title} (${lines.length})`);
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

  function entryRemainder(entryEl) {
    if (!entryEl) return "";
    const text = String(entryEl.value || "");
    const start = entryEl.selectionStart ?? text.length;
    const end = entryEl.selectionEnd ?? text.length;
    return (text.slice(0, start) + text.slice(end)).trim();
  }

  function isPlainSearchOrPartial(pasted, entryEl, isEntryTarget) {
    if (pasted.length <= PLAIN_SEARCH_MAX_CHARS && !/[@,;\t<>\r\n]/.test(pasted)) {
      return true;
    }
    if (isEntryTarget && entryEl) {
      const remaining = entryRemainder(entryEl);
      if (remaining.length > 0 && pasted.length <= MID_TOKEN_MAX_CHARS && !/[,;\t\r\n]/.test(pasted)) {
        return true;
      }
    }
    return false;
  }

  function mount({ owner, update, notify }) {
    callbacks = {
      owner: typeof owner === "function" ? owner : () => "",
      update: typeof update === "function" ? update : () => {},
      notify: typeof notify === "function" ? notify : () => {},
    };
    const get = id => document.getElementById("compose-recipient-paste-" + id);
    const dialog = document.getElementById("compose-recipient-paste");
    if (!dialog) return;
    const compose = document.getElementById("compose");
    const inputs = Object.fromEntries(FIELDS.map(id => [id, document.getElementById("compose-" + id)]));
    const entries = Object.fromEntries(FIELDS.map(id => [id, document.getElementById("compose-" + id + "-entry")]));
    const target = get("target");
    const textInput = get("text");
    const status = get("status");
    const preview = get("preview");
    const cancel = get("cancel");
    const confirm = get("confirm");
    const form = get("form");
    if (!inputs.to || !target || !textInput || !status || !preview || !cancel || !confirm || !form) return;
    const titleEl = get("title");
    if (titleEl && !titleEl.querySelector("svg.ico")) titleEl.prepend(createIcon("title"));
    const helpEl = get("help");
    if (helpEl) helpEl.textContent = "Paste one column or address list (up to 64,000 chars). Stays local.";
    let busyOverlay = dialog.querySelector(".recipient-paste-busy");
    if (!busyOverlay) {
      busyOverlay = document.createElement("div");
      busyOverlay.className = "recipient-paste-busy";
      busyOverlay.setAttribute("role", "status");
      busyOverlay.setAttribute("aria-live", "polite");
      busyOverlay.hidden = true;
      const spinner = document.createElement("span");
      spinner.className = "recipient-paste-spin";
      spinner.setAttribute("aria-hidden", "true");
      const label = document.createElement("span");
      label.textContent = "Updating recipients…";
      busyOverlay.append(spinner, label);
      dialog.append(busyOverlay);
    }
    function setBusy(active) {
      busyOverlay.hidden = !active;
      if (active) dialog.setAttribute("aria-busy", "true");
      else dialog.removeAttribute("aria-busy");
    }

    let draft = null;
    let parsed = null;
    let returnFocusEl = null;

    const current = () => Object.fromEntries(FIELDS.map(id => [id, inputs[id].value]));
    const matches = values => Object.keys(values).every(id => inputs[id].value === values[id]);
    const owns = entry => !!(entry && entry.owner === callbacks.owner() && matches(entry.values));
    const EventCtor = () => (typeof window !== "undefined" && window.Event) || globalThis.Event;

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
      setBusy(false);
      draft = null;
      parsed = null;
      returnFocusEl = null;
      textInput.value = "";
      status.textContent = "";
      status.classList.remove("error");
      preview.replaceChildren();
      preview.hidden = true;
      confirm.disabled = true;
      confirm.textContent = "Add recipients";
    }

    function focusTarget(el) {
      if (el && !el.disabled && !el.readOnly && el.isConnected && typeof el.focus === "function") {
        el.focus();
      }
    }

    function close(restoreFocus, options) {
      const targetFocus = restoreFocus === true ? returnFocusEl : (restoreFocus || null);
      if (!dialog.open) {
        clearState();
        if (targetFocus) focusTarget(targetFocus);
        return Promise.resolve();
      }
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      const closing = motion?.closeModal
        ? motion.closeModal(dialog, options)
        : (dialog.close(), Promise.resolve());
      if (!dialog.open) {
        clearState();
        if (targetFocus) focusTarget(targetFocus);
        return closing;
      }
      const closedDraft = draft;
      return closing.then(() => {
        if (dialog.open || draft !== closedDraft) return;
        clearState();
        if (targetFocus) focusTarget(targetFocus);
      });
    }

    function openPreviewModal(field, initialText, oversized, focusTargetEl) {
      const scope = callbacks.owner();
      if (!scope) return;
      returnFocusEl = focusTargetEl || entries[field] || inputs[field] || null;
      draft = { owner: scope, values: current() };
      target.value = ROLES[field] ? field : "to";
      textInput.value = oversized ? "" : initialText;
      renderPreview(textInput.value, oversized);
      const motion = typeof window !== "undefined" ? window.morrowMotion : null;
      if (motion?.openModal) motion.openModal(dialog);
      else if (!dialog.open) dialog.showModal();
      textInput.focus();
    }

    function applyRecipientsToField(field, validRows, { clearSelection = false, baseValue = inputs[field].value } = {}) {
      const moveApi = typeof window !== "undefined" ? window.morrowComposeRecipientMove : null;
      if (moveApi && typeof moveApi.appendRecipients === "function") {
        moveApi.appendRecipients(field, validRows, { clearSelection });
        return;
      }
      inputs[field].value = appendRecipients(baseValue, validRows);
      const Ctor = EventCtor();
      inputs[field].dispatchEvent(new Ctor("input", { bubbles: true }));
      inputs[field].dispatchEvent(new Ctor("change", { bubbles: true }));
      callbacks.update();
    }

    function handleFieldPaste(field, targetEl, isEntryTarget, event) {
      const pasted = event.clipboardData?.getData("text/plain");
      if (typeof pasted !== "string") return;
      if (!callbacks.owner() || targetEl.disabled || targetEl.readOnly) return;

      const entryEl = entries[field] || targetEl;
      const focusBack = entries[field] || inputs[field];

      // Bound large clipboard payloads before regex/line-splitting work.
      if (pasted.length > MAX_CHARS) {
        event.preventDefault();
        openPreviewModal(field, "", true, focusBack);
        return;
      }

      if (isPlainSearchOrPartial(pasted, entryEl, isEntryTarget)) {
        return;
      }

      const cleaned = stripTrailingBlankLines(pasted);
      if (!cleaned) {
        if (/[\r\n]/.test(pasted)) event.preventDefault();
        return;
      }

      const label = ROLES[field];
      const result = parseBatch(cleaned, inputs[field].value, label);
      const remaining = isEntryTarget ? entryRemainder(entryEl) : "";
      const clearSelection = isEntryTarget && remaining === "";

      if (!result.error && result.invalid.length === 0) {
        if (result.valid.length >= 1 && result.valid.length <= AUTO_MAX_COUNT) {
          event.preventDefault();
          applyRecipientsToField(field, result.valid, { clearSelection });
          refresh();
          if (result.valid.length > 1 || result.duplicates.length > 0) {
            const added = `${result.valid.length} recipient${result.valid.length === 1 ? "" : "s"}`;
            const dupNote = result.duplicates.length
              ? ` (${result.duplicates.length} duplicate${result.duplicates.length === 1 ? "" : "s"} skipped)`
              : "";
            callbacks.notify(`Added ${added} to ${label}${dupNote}.`);
          }
          return;
        }
        if (result.valid.length === 0 && result.duplicates.length > 0) {
          event.preventDefault();
          const moveApi = typeof window !== "undefined" ? window.morrowComposeRecipientMove : null;
          if (clearSelection && entryEl.value) {
            if (moveApi && typeof moveApi.appendRecipients === "function") {
              moveApi.appendRecipients(field, [], { clearSelection: true });
            } else {
              entryEl.value = "";
            }
          }
          callbacks.notify(
            result.duplicates.length === 1
              ? `Already in ${label}.`
              : `All ${result.duplicates.length} pasted addresses are already in ${label}.`,
          );
          return;
        }
      }

      event.preventDefault();
      openPreviewModal(field, cleaned, !!result.error, focusBack);
    }

    refresh = () => {
      if (dialog.open && dialog.dataset.closing !== "1" && !owns(draft)) void close(false);
    };

    if (mountedDialogs.has(dialog)) {
      refresh();
      return;
    }
    mountedDialogs.add(dialog);

    for (const field of FIELDS) {
      if (entries[field]) {
        entries[field].addEventListener("paste", event => handleFieldPaste(field, entries[field], true, event));
      }
      if (inputs[field]) {
        inputs[field].addEventListener("paste", event => handleFieldPaste(field, inputs[field], false, event));
      }
    }

    target.addEventListener("change", () => {
      if (dialog.open && dialog.dataset.closing !== "1") renderPreview(textInput.value);
    });

    textInput.addEventListener("input", () => {
      if (dialog.open && dialog.dataset.closing !== "1") renderPreview(textInput.value);
    });

    textInput.addEventListener("paste", event => {
      const pasted = event.clipboardData?.getData("text/plain");
      if (typeof pasted !== "string" || !dialog.open || dialog.dataset.closing === "1") return;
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

    cancel.addEventListener("click", () => { void close(true); });
    dialog.addEventListener("cancel", event => {
      event.preventDefault();
      void close(true);
    });
    dialog.addEventListener("close", () => {
      if (!dialog.open && (draft || textInput.value)) clearState();
    });

    form.addEventListener("submit", event => {
      event.preventDefault();
      if (dialog.dataset.closing === "1") return;
      if (!dialog.open || !owns(draft)) {
        void close(true);
        callbacks.notify("Draft changed. Paste recipients again.", true);
        return;
      }
      const field = parsed?.field || target.value;
      const label = ROLES[field];
      const result = parsed?.result;
      if (!label || !result || result.error || !result.valid.length) return;
      const validRows = result.valid;
      const addedCount = validRows.length;
      const baseValue = draft.values[field];
      setBusy(true);
      const afterClose = close(false);
      applyRecipientsToField(field, validRows, { clearSelection: false, baseValue });
      refresh();
      const targetEl = entries[field] || inputs[field];
      if (!dialog.open) {
        setBusy(false);
        focusTarget(targetEl);
      } else {
        void afterClose.then(() => {
          setBusy(false);
          if (!dialog.open) focusTarget(targetEl);
        });
      }
      callbacks.notify(`Added ${addedCount} recipient${addedCount === 1 ? "" : "s"} to ${label}.`);
    });

    compose?.addEventListener("close", () => {
      if (!compose.open && dialog.open) void close(false, { immediate: true });
      refresh();
    });

    refresh();
  }

  return {
    MAX_CHARS,
    AUTO_MAX_COUNT,
    mailboxKey,
    maskComments,
    parseRecipientToken,
    parseRecipientTokens,
    stripTrailingBlankLines,
    extractExistingKeys,
    parseBatch,
    appendRecipients,
    formatSummary,
    mount,
    refresh: () => refresh(),
  };
});
