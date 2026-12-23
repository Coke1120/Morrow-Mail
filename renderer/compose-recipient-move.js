/* Inline recipient chips, HTML5 drag & drop across To/Cc/Bcc, keyboard moves, and undo. */
(function (root, factory) {
  if (typeof module === "object" && module.exports) {
    module.exports = factory(require("./compose-recipient-paste"), require("../shared/recipient-suggest"));
  } else {
    root.morrowComposeRecipientMove = factory(root.morrowComposeRecipientPaste, root.morrowRecipientSuggest);
  }
})(typeof window === "object" ? window : globalThis, function (pasteApi, suggestApi) {
  "use strict";

  const ROLES = { to: "To", cc: "Cc", bcc: "Bcc" };
  const FIELDS = Object.keys(ROLES);
  const HOVER_REVEAL_MS = 160;
  const mountedCompose = new WeakSet();
  let callbacks = { owner: () => "", update: () => {}, notify: () => {}, reveal: () => {} };
  let refresh = () => {};
  let apiRefs = {
    appendRecipients: () => {},
    chipEmails: () => [],
    acceptSuggest: () => false,
  };

  function formatChipLabel(text) {
    return String(text || "").replace(/^"((?:[^"\\]|\\.)*)"\s*(?=<)/, (_, name) => name.replace(/\\(.)/g, "$1") + " ");
  }

  function mount({ owner, update, notify, reveal }) {
    callbacks = {
      owner: typeof owner === "function" ? owner : () => "",
      update: typeof update === "function" ? update : () => {},
      notify: typeof notify === "function" ? notify : () => {},
      reveal: typeof reveal === "function" ? reveal : () => {},
    };

    const compose = document.getElementById("compose");
    const undoRow = document.getElementById("compose-recipient-undo-row");
    const undo = document.getElementById("compose-recipient-move-undo");
    const inputs = Object.fromEntries(FIELDS.map(id => [id, document.getElementById("compose-" + id)]));
    const entries = Object.fromEntries(FIELDS.map(id => [id, document.getElementById("compose-" + id + "-entry")]));
    const boxes = Object.fromEntries(FIELDS.map(id => [id, document.getElementById("compose-" + id + "-box")]));
    const lists = Object.fromEntries(FIELDS.map(id => [id, document.getElementById("compose-" + id + "-chips")]));
    const rows = Object.fromEntries(FIELDS.map(id => [id, document.getElementById("compose-" + id + "-row")]));
    const showToggles = {
      cc: document.getElementById("compose-show-cc"),
      bcc: document.getElementById("compose-show-bcc"),
    };
    if (!compose || !inputs.to || !entries.to || !boxes.to || !lists.to || !rows.to) return;

    const fieldState = Object.fromEntries(FIELDS.map(id => [id, { chips: [], lastCanonical: "" }]));
    const rowDragDepth = new Map();
    let activeDrag = null;
    let lastMove = null;
    let hoverRevealTimer = 0;
    let hoverRevealField = "";
    let internalInputWrite = false;
    let internalEntryWrite = false;

    const EventCtor = () => (typeof window !== "undefined" && window.Event) || globalThis.Event;
    const paste = () => pasteApi || (typeof window !== "undefined" ? window.morrowComposeRecipientPaste : null);
    const suggest = () => suggestApi || (typeof window !== "undefined" ? window.morrowRecipientSuggest : null);

    const matches = values => Object.keys(values).every(id => inputs[id]?.value === values[id]);
    const owns = entry => !!(entry && entry.owner === callbacks.owner() && matches(entry.values));
    const isLocked = field => !!(inputs[field]?.disabled || inputs[field]?.readOnly || !callbacks.owner());

    function clearHoverTimer() {
      if (hoverRevealTimer) clearTimeout(hoverRevealTimer);
      hoverRevealTimer = 0;
      hoverRevealField = "";
    }

    function clearDropUI() {
      clearHoverTimer();
      rowDragDepth.clear();
      for (const field of FIELDS) rows[field]?.classList.remove("is-recipient-drop-target");
      showToggles.cc?.classList.remove("is-recipient-drop-target");
      showToggles.bcc?.classList.remove("is-recipient-drop-target");
    }

    function highlightDropTarget(el) {
      for (const field of FIELDS) {
        if (rows[field] && rows[field] !== el) rows[field].classList.remove("is-recipient-drop-target");
      }
      if (showToggles.cc && showToggles.cc !== el) showToggles.cc.classList.remove("is-recipient-drop-target");
      if (showToggles.bcc && showToggles.bcc !== el) showToggles.bcc.classList.remove("is-recipient-drop-target");
      el?.classList.add("is-recipient-drop-target");
    }

    function canDropOnField(targetField) {
      return !!(activeDrag && callbacks.owner() && activeDrag.owner === callbacks.owner()
        && activeDrag.fromField !== targetField && !isLocked(targetField));
    }

    function syncFieldLock(field) {
      const input = inputs[field];
      const entry = entries[field];
      const box = boxes[field];
      const list = lists[field];
      if (!input || !entry || !box || !list) return;
      const disabled = !!input.disabled;
      const readOnly = !!input.readOnly;
      const locked = disabled || readOnly || !callbacks.owner();
      entry.disabled = disabled;
      entry.readOnly = readOnly;
      if (disabled) box.dataset.disabled = "1";
      else delete box.dataset.disabled;
      if (readOnly) box.dataset.readonly = "1";
      else delete box.dataset.readonly;
      for (const chipEl of list.children) {
        chipEl.setAttribute("draggable", locked ? "false" : "true");
        const removeBtn = chipEl.querySelector(".recipient-chip-remove");
        if (removeBtn) removeBtn.disabled = locked;
      }
    }

    function refreshUndo() {
      if (!undo) return;
      const hide = !owns(lastMove);
      undo.hidden = hide;
      if (undoRow) undoRow.hidden = hide;
    }

    function focusEntry(field, caret) {
      const entry = entries[field];
      if (!entry || entry.disabled || typeof entry.focus !== "function") return;
      entry.focus();
      if (typeof caret === "number" && typeof entry.setSelectionRange === "function") {
        try { entry.setSelectionRange(caret, caret); } catch { /* ignore hidden/detached */ }
      }
    }

    function focusChip(field, index) {
      const list = lists[field];
      const chipEl = list?.children?.[index];
      if (chipEl && typeof chipEl.focus === "function") chipEl.focus();
      else focusEntry(field);
    }

    function dispatchEntryClearInput(field) {
      const entry = entries[field];
      if (!entry) return;
      const Ctor = EventCtor();
      internalEntryWrite = true;
      try { entry.dispatchEvent(new Ctor("input", { bubbles: true })); }
      finally { internalEntryWrite = false; }
    }

    function commitToCanonical(field, { fireChange = false } = {}) {
      const input = inputs[field];
      const entry = entries[field];
      if (!input || !entry) return;
      const next = [...fieldState[field].chips.map(chip => chip.text), entry.value.trim()].filter(Boolean).join(", ");
      const changed = input.value !== next;
      fieldState[field].lastCanonical = next;
      internalInputWrite = true;
      input.value = next;
      try {
        const Ctor = EventCtor();
        if (changed || fireChange) input.dispatchEvent(new Ctor("input", { bubbles: true }));
        if (fireChange) input.dispatchEvent(new Ctor("change", { bubbles: true }));
      } finally {
        internalInputWrite = false;
      }
      if (lastMove && Object.hasOwn(lastMove.values, field) && !matches(lastMove.values)) lastMove = null;
      if (fireChange) callbacks.update();
      refreshUndo();
    }

    function removeChip(field, index, { focusTarget = "chip" } = {}) {
      if (isLocked(field)) return;
      const chips = fieldState[field].chips;
      if (index < 0 || index >= chips.length) return;
      chips.splice(index, 1);
      renderChips(field);
      commitToCanonical(field, { fireChange: true });
      if (focusTarget === "entry" || !chips.length) focusEntry(field, 0);
      else focusChip(field, Math.min(index, chips.length - 1));
    }

    function editChip(field, index) {
      if (isLocked(field)) return;
      const chips = fieldState[field].chips;
      const chip = chips[index];
      if (!chip) return;
      const entry = entries[field];
      chips.splice(index, 1);
      const existingEntry = entry.value.trim();
      internalEntryWrite = true;
      entry.value = existingEntry ? `${chip.text}, ${existingEntry}` : chip.text;
      internalEntryWrite = false;
      renderChips(field);
      commitToCanonical(field, { fireChange: true });
      entry.focus();
      if (typeof entry.setSelectionRange === "function") {
        try { entry.setSelectionRange(0, chip.text.length); } catch { /* ignore */ }
      }
    }

    function moveChip(fromField, index, toField, { focusMoved = false, expectedEmail = "" } = {}) {
      const scope = callbacks.owner();
      if (!scope || fromField === toField || isLocked(fromField) || isLocked(toField)) return false;
      syncFieldIfStale(fromField);
      syncFieldIfStale(toField);
      const sourceChips = fieldState[fromField].chips;
      let resolvedIndex = index;
      if (expectedEmail && sourceChips[resolvedIndex]?.email !== expectedEmail) {
        resolvedIndex = sourceChips.findIndex(item => item.email === expectedEmail);
      }
      const chip = sourceChips[resolvedIndex];
      if (!chip) return false;

      const prevFrom = inputs[fromField].value;
      const prevTo = inputs[toField].value;
      sourceChips.splice(resolvedIndex, 1);

      const destChips = fieldState[toField].chips;
      const existingIdx = destChips.findIndex(item => item.email === chip.email);
      let destIdx;
      let replaced = false;
      if (existingIdx >= 0) {
        destChips[existingIdx] = chip;
        // Remove any legacy duplicate entries of the same normalized mailbox.
        for (let i = destChips.length - 1; i > existingIdx; i -= 1) {
          if (destChips[i].email === chip.email) destChips.splice(i, 1);
        }
        destIdx = existingIdx;
        replaced = true;
      } else {
        destChips.push(chip);
        destIdx = destChips.length - 1;
      }

      renderChips(fromField);
      renderChips(toField);
      commitToCanonical(fromField, { fireChange: true });
      commitToCanonical(toField, { fireChange: true });

      lastMove = {
        owner: scope,
        before: { [fromField]: prevFrom, [toField]: prevTo },
        values: { [fromField]: inputs[fromField].value, [toField]: inputs[toField].value },
        restoreFocusField: fromField,
      };
      refresh();
      callbacks.notify(
        replaced
          ? `Moved recipient to ${ROLES[toField]} (replaced existing entry). You can undo the move in Compose.`
          : `Moved recipient to ${ROLES[toField]}. You can undo the move in Compose.`,
      );
      if (focusMoved) focusChip(toField, destIdx);
      return true;
    }

    function handleChipKeydown(field, index, event) {
      if (event.isComposing || event.keyCode === 229) return;
      const { key, code, altKey, ctrlKey, metaKey, shiftKey } = event;
      if (ctrlKey || metaKey || shiftKey) return;

      if (altKey) {
        let targetField = "";
        if (key === "ArrowDown" || key === "ArrowRight") {
          targetField = FIELDS[(FIELDS.indexOf(field) + 1) % FIELDS.length];
        } else if (key === "ArrowUp" || key === "ArrowLeft") {
          targetField = FIELDS[(FIELDS.indexOf(field) + FIELDS.length - 1) % FIELDS.length];
        } else {
          const lower = typeof key === "string" ? key.toLowerCase() : "";
          if (code === "KeyT" || lower === "t") targetField = "to";
          else if (code === "KeyC" || lower === "c") targetField = "cc";
          else if (code === "KeyB" || lower === "b") targetField = "bcc";
        }
        if (!targetField) return;
        event.preventDefault();
        event.stopPropagation();
        if (targetField !== field) moveChip(field, index, targetField, { focusMoved: true });
        return;
      }

      if (key === "ArrowLeft") {
        event.preventDefault();
        event.stopPropagation();
        if (index > 0) focusChip(field, index - 1);
      } else if (key === "ArrowRight") {
        event.preventDefault();
        event.stopPropagation();
        if (index + 1 < fieldState[field].chips.length) focusChip(field, index + 1);
        else focusEntry(field, 0);
      } else if (key === "Backspace" || key === "Delete") {
        event.preventDefault();
        event.stopPropagation();
        removeChip(field, index, { focusTarget: "chip" });
      } else if (key === "Enter" || key === "F2") {
        event.preventDefault();
        event.stopPropagation();
        editChip(field, index);
      }
    }

    function renderChips(field) {
      const list = lists[field];
      if (!list) return;
      const locked = isLocked(field);
      const frag = document.createDocumentFragment();
      fieldState[field].chips.forEach((chip, index) => {
        const labelText = formatChipLabel(chip.text);
        const pill = document.createElement("span");
        pill.className = "recipient-chip";
        pill.setAttribute("role", "listitem");
        pill.tabIndex = 0;
        pill.setAttribute("draggable", locked ? "false" : "true");
        pill.dataset.recipientIndex = String(index);
        pill.setAttribute("aria-label", labelText);
        pill.title = chip.text;

        const label = document.createElement("span");
        label.className = "recipient-chip-label";
        label.textContent = labelText;

        const removeBtn = document.createElement("button");
        removeBtn.type = "button";
        removeBtn.className = "recipient-chip-remove";
        removeBtn.tabIndex = -1;
        removeBtn.disabled = locked;
        removeBtn.setAttribute("aria-label", `Remove ${labelText}`);
        removeBtn.title = "Remove";
        removeBtn.textContent = "×";

        pill.append(label, removeBtn);

        pill.addEventListener("dragstart", event => {
          const scope = callbacks.owner();
          if (!scope || isLocked(field)) {
            event.preventDefault();
            return;
          }
          activeDrag = { owner: scope, fromField: field, index, text: chip.text, email: chip.email };
          pill.classList.add("is-dragging");
          if (event.dataTransfer) {
            event.dataTransfer.effectAllowed = "move";
            event.dataTransfer.setData("text/plain", chip.text);
          }
          event.stopPropagation();
        });
        pill.addEventListener("dragend", () => {
          activeDrag = null;
          pill.classList.remove("is-dragging");
          clearDropUI();
        });
        pill.addEventListener("keydown", event => handleChipKeydown(field, index, event));
        pill.addEventListener("dblclick", event => {
          event.stopPropagation();
          editChip(field, index);
        });
        removeBtn.addEventListener("click", event => {
          event.stopPropagation();
          removeChip(field, index, { focusTarget: "entry" });
        });

        frag.appendChild(pill);
      });
      list.replaceChildren(frag);
      syncFieldLock(field);
    }

    function syncFromCanonical(field) {
      const input = inputs[field];
      const entry = entries[field];
      const p = paste();
      if (!input || !entry || !p) return;
      const raw = input.value;
      const { chips, remainder } = p.parseRecipientTokens(raw);
      fieldState[field].chips = chips;
      fieldState[field].lastCanonical = raw;
      internalEntryWrite = true;
      entry.value = remainder;
      internalEntryWrite = false;
      renderChips(field);
    }

    function syncFieldIfStale(field) {
      const input = inputs[field];
      if (input && input.value !== fieldState[field].lastCanonical) syncFromCanonical(field);
    }

    function commitParsedChips(field, newChips) {
      const p = paste();
      if (!p) return { added: 0, duplicates: 0 };
      const existing = new Set(fieldState[field].chips.map(chip => chip.email));
      let added = 0;
      let duplicates = 0;
      for (const chip of newChips) {
        if (!chip || !chip.email) continue;
        if (existing.has(chip.email)) {
          duplicates += 1;
          continue;
        }
        existing.add(chip.email);
        fieldState[field].chips.push(chip);
        added += 1;
      }
      return { added, duplicates };
    }

    function tryExtractDelimitedChips(field) {
      const entry = entries[field];
      const p = paste();
      const s = suggest();
      if (!entry || !p || !s) return false;
      const text = entry.value;
      if (!text.includes(",") && !text.includes(";")) return false;
      const caret = entry.selectionStart ?? text.length;
      const selEnd = entry.selectionEnd ?? caret;
      const extracted = [];
      let lastEnd = -1;
      for (const range of s.recipientRanges(text, { trailingComments: true })) {
        if (range.end >= text.length) break;
        if (caret <= range.end || selEnd <= range.end) break;
        const raw = text.slice(range.start, range.end).trim();
        if (!raw) {
          lastEnd = range.end;
          continue;
        }
        const parsed = p.parseRecipientToken(raw);
        if (!parsed) break;
        extracted.push(parsed);
        lastEnd = range.end;
      }
      if (lastEnd < 0) return false;
      const { added, duplicates } = commitParsedChips(field, extracted);
      const tailStart = lastEnd + 1;
      const rawTail = text.slice(tailStart);
      const trimmedTail = rawTail.trimStart();
      const leadTrim = rawTail.length - trimmedTail.length;
      const nextCaret = caret >= tailStart + leadTrim ? caret - (tailStart + leadTrim) : 0;

      internalEntryWrite = true;
      entry.value = trimmedTail;
      internalEntryWrite = false;
      if (typeof entry.setSelectionRange === "function") {
        try { entry.setSelectionRange(nextCaret, nextCaret); } catch { /* ignore */ }
      }
      renderChips(field);
      commitToCanonical(field, { fireChange: true });
      if (!trimmedTail) dispatchEntryClearInput(field);
      if (duplicates > 0 && added === 0) callbacks.notify(`Already in ${ROLES[field]}.`);
      return true;
    }

    function commitFullEntry(field) {
      const entry = entries[field];
      const p = paste();
      if (!entry || !p || entry.disabled || entry.readOnly) return false;
      const raw = entry.value.trim();
      if (!raw) return false;
      const parsed = p.parseRecipientTokens(raw);
      if (!parsed.chips.length || parsed.remainder) return false;
      const { added, duplicates } = commitParsedChips(field, parsed.chips);
      internalEntryWrite = true;
      entry.value = "";
      internalEntryWrite = false;
      renderChips(field);
      commitToCanonical(field, { fireChange: true });
      dispatchEntryClearInput(field);
      if (duplicates > 0 && added === 0) callbacks.notify(`Already in ${ROLES[field]}.`);
      return true;
    }

    function scheduleToggleReveal(field, btn) {
      if (hoverRevealField === field && hoverRevealTimer) return;
      clearHoverTimer();
      hoverRevealField = field;
      hoverRevealTimer = setTimeout(() => {
        hoverRevealTimer = 0;
        hoverRevealField = "";
        if (!canDropOnField(field)) return;
        btn.classList.remove("is-recipient-drop-target");
        callbacks.reveal(field);
        highlightDropTarget(rows[field]);
      }, HOVER_REVEAL_MS);
    }

    apiRefs = {
      appendRecipients(field, items, { clearSelection = false } = {}) {
        if (!ROLES[field] || !inputs[field]) return;
        syncFieldIfStale(field);
        if (clearSelection && entries[field]) {
          internalEntryWrite = true;
          entries[field].value = "";
          internalEntryWrite = false;
        }
        const p = paste();
        const normalized = (items || []).map(item => {
          const text = String(item?.text || "").trim();
          const email = item?.email || (p ? p.mailboxKey(text) : "");
          return text && email ? { text, email } : null;
        }).filter(Boolean);
        commitParsedChips(field, normalized);
        renderChips(field);
        commitToCanonical(field, { fireChange: true });
        if (clearSelection || !entries[field]?.value) dispatchEntryClearInput(field);
      },
      chipEmails(inputOrField) {
        const field = ROLES[inputOrField]
          ? inputOrField
          : FIELDS.find(id => entries[id] === inputOrField || inputs[id] === inputOrField);
        if (!field) return [];
        syncFieldIfStale(field);
        return fieldState[field].chips.map(chip => chip.email);
      },
      acceptSuggest(entryEl, choice, snapshot) {
        const field = FIELDS.find(id => entries[id] === entryEl || inputs[id] === entryEl);
        const s = suggest();
        const p = paste();
        if (!field || !s || !p || !snapshot) return false;
        syncFieldIfStale(field);
        const next = s.applyChoice(snapshot.value, choice, snapshot.range);
        const parsed = p.parseRecipientTokens(next);
        commitParsedChips(field, parsed.chips);
        internalEntryWrite = true;
        entries[field].value = parsed.remainder;
        internalEntryWrite = false;
        renderChips(field);
        commitToCanonical(field, { fireChange: true });
        if (!parsed.remainder) dispatchEntryClearInput(field);
        return true;
      },
    };

    refresh = () => {
      for (const field of FIELDS) {
        if (!inputs[field] || !entries[field]) continue;
        if (inputs[field].value !== fieldState[field].lastCanonical) syncFromCanonical(field);
        else syncFieldLock(field);
      }
      if (!callbacks.owner()) {
        activeDrag = null;
        clearDropUI();
      }
      refreshUndo();
    };

    if (mountedCompose.has(compose)) {
      refresh();
      return;
    }
    mountedCompose.add(compose);

    for (const field of FIELDS) {
      const input = inputs[field];
      const entry = entries[field];
      const box = boxes[field];
      const row = rows[field];
      if (!input || !entry || !box || !row) continue;

      input.focus = options => focusEntry(field);
      input.addEventListener("focus", () => {
        if (document.activeElement === input) focusEntry(field);
      });

      const onExternalChange = () => {
        if (internalInputWrite) return;
        if (input.value !== fieldState[field].lastCanonical) syncFromCanonical(field);
        if (lastMove && Object.hasOwn(lastMove.values, field) && !matches(lastMove.values)) lastMove = null;
        refreshUndo();
      };
      input.addEventListener("input", onExternalChange);
      input.addEventListener("change", onExternalChange);

      box.addEventListener("click", event => {
        if (event.target?.closest?.(".recipient-chip, .recipient-chip-remove")) return;
        focusEntry(field);
      });

      entry.addEventListener("input", event => {
        if (internalEntryWrite || entry.disabled || entry.readOnly) return;
        if (!event.isComposing && tryExtractDelimitedChips(field)) return;
        commitToCanonical(field, { fireChange: false });
      });

      entry.addEventListener("compositionend", () => {
        if (entry.disabled || entry.readOnly) return;
        if (!tryExtractDelimitedChips(field)) commitToCanonical(field, { fireChange: false });
      });

      entry.addEventListener("keydown", event => {
        if (event.isComposing || event.keyCode === 229) return;
        if ((event.key === "ArrowLeft" || event.key === "Backspace")
            && !event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
          if (entry.selectionStart === 0 && entry.selectionEnd === 0 && fieldState[field].chips.length > 0) {
            event.preventDefault();
            focusChip(field, fieldState[field].chips.length - 1);
          }
          return;
        }
        if (event.key === "Enter" && !event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
          if (event.defaultPrevented) return;
          if (commitFullEntry(field)) event.preventDefault();
        }
      });

      entry.addEventListener("blur", () => {
        commitFullEntry(field);
      });

      row.addEventListener("dragenter", event => {
        if (!canDropOnField(field)) return;
        event.preventDefault();
        rowDragDepth.set(row, (rowDragDepth.get(row) || 0) + 1);
        highlightDropTarget(row);
      });

      row.addEventListener("dragover", event => {
        if (!canDropOnField(field)) return;
        event.preventDefault();
        if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
        rowDragDepth.set(row, Math.max(1, rowDragDepth.get(row) || 0));
        highlightDropTarget(row);
      });

      row.addEventListener("dragleave", event => {
        if (event.relatedTarget && row.contains(event.relatedTarget)) return;
        const depth = Math.max(0, (rowDragDepth.get(row) || 0) - 1);
        rowDragDepth.set(row, depth);
        if (depth === 0) row.classList.remove("is-recipient-drop-target");
      });

      row.addEventListener("drop", event => {
        const canDrop = canDropOnField(field);
        const drag = activeDrag;
        clearDropUI();
        if (!canDrop || !drag) return;
        event.preventDefault();
        event.stopPropagation();
        activeDrag = null;
        moveChip(drag.fromField, drag.index, field, { focusMoved: true, expectedEmail: drag.email });
      });
    }

    for (const field of ["cc", "bcc"]) {
      const btn = showToggles[field];
      if (!btn) continue;
      btn.addEventListener("dragenter", event => {
        if (!canDropOnField(field)) return;
        event.preventDefault();
        event.stopPropagation();
        highlightDropTarget(btn);
        scheduleToggleReveal(field, btn);
      });
      btn.addEventListener("dragover", event => {
        if (!canDropOnField(field)) return;
        event.preventDefault();
        event.stopPropagation();
        if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
        highlightDropTarget(btn);
        scheduleToggleReveal(field, btn);
      });
      btn.addEventListener("dragleave", event => {
        if (event.relatedTarget && btn.contains(event.relatedTarget)) return;
        if (hoverRevealField === field) clearHoverTimer();
        btn.classList.remove("is-recipient-drop-target");
      });
      btn.addEventListener("drop", event => {
        const canDrop = canDropOnField(field);
        const drag = activeDrag;
        clearDropUI();
        if (!canDrop || !drag) return;
        event.preventDefault();
        event.stopPropagation();
        activeDrag = null;
        moveChip(drag.fromField, drag.index, field, { focusMoved: true, expectedEmail: drag.email });
      });
    }

    undo?.addEventListener("click", () => {
      if (!owns(lastMove)) return;
      const { before, restoreFocusField } = lastMove;
      lastMove = null;
      internalInputWrite = true;
      try {
        for (const [id, value] of Object.entries(before)) {
          if (!inputs[id]) continue;
          inputs[id].value = value;
          syncFromCanonical(id);
        }
        const Ctor = EventCtor();
        for (const id of Object.keys(before)) {
          inputs[id]?.dispatchEvent(new Ctor("input", { bubbles: true }));
          inputs[id]?.dispatchEvent(new Ctor("change", { bubbles: true }));
        }
      } finally {
        internalInputWrite = false;
      }
      callbacks.update();
      refresh();
      if (restoreFocusField) focusEntry(restoreFocusField);
      callbacks.notify("Recipient move undone.");
    });

    compose.addEventListener("close", () => {
      activeDrag = null;
      clearDropUI();
      refresh();
    });

    document.addEventListener("dragend", () => {
      activeDrag = null;
      clearDropUI();
    });

    refresh();
  }

  return {
    mount,
    refresh: () => refresh(),
    appendRecipients: (...args) => apiRefs.appendRecipients(...args),
    chipEmails: (...args) => apiRefs.chipEmails(...args),
    acceptSuggest: (...args) => apiRefs.acceptSuggest(...args),
  };
});
