(function () {
  "use strict";
  const MIN_ITEMS = 2, MAX_ITEMS = 15, LOCAL_ACCOUNT_ID = "__morrow_local__", CARD_ID = "selection-digest";
  let state = null, seq = 0;

  const makeReqId = () => globalThis.crypto?.randomUUID
    ? "digest-" + globalThis.crypto.randomUUID()
    : `digest-${Date.now()}-${++seq}`;

  function disabledReason(messages, selection) {
    if (!Array.isArray(messages) || !messages.length) return "Select 2 to 15 messages to summarize.";
    if (Array.isArray(selection?.ids) && selection.ids.length !== messages.length) {
      return "A selected message is unavailable. Select the originals again.";
    }
    if (messages.length < MIN_ITEMS) return "Select 2 to 15 messages to summarize.";
    if (messages.length > MAX_ITEMS) return "Select up to 15 messages to summarize.";
    if (messages.some(m => m && (m.isDraft || m.outbox))) {
      return "Exclude drafts and Outbox messages before summarizing.";
    }
    return "";
  }

  function clipLabel(raw, max, fallback) {
    const text = String(raw || "").replace(/\s+/g, " ").trim();
    if (!text) return fallback;
    const angle = text.indexOf("<");
    const clean = (angle > 0 ? text.slice(0, angle) : text).replace(/^["']|["']$/g, "").trim() || text;
    return clean.length > max ? clean.slice(0, max - 1) + "…" : clean;
  }

  function makeEl(tag, className, text) {
    const el = document.createElement(tag);
    if (className) el.className = className;
    if (text != null) el.textContent = text;
    return el;
  }

  function ensureCard() {
    let card = document.getElementById(CARD_ID);
    if (card) return card;
    card = makeEl("section", "message-summary selection-digest");
    card.id = CARD_ID;
    card.setAttribute("aria-label", "Selected messages digest");
    card.hidden = true;
    const head = makeEl("div", "message-summary-heading selection-digest-heading");
    const meta = makeEl("span", "hint selection-digest-meta");
    meta.dataset.role = "digest-meta";
    const actions = makeEl("div", "selection-digest-actions");
    const cancelBtn = makeEl("button", "ghost", "Cancel");
    cancelBtn.type = "button";
    cancelBtn.dataset.action = "digest-cancel";
    cancelBtn.addEventListener("click", cancel);
    const dismissBtn = makeEl("button", "ghost", "Dismiss");
    dismissBtn.type = "button";
    dismissBtn.dataset.action = "digest-dismiss";
    dismissBtn.addEventListener("click", dismiss);
    actions.append(cancelBtn, dismissBtn);
    head.append(makeEl("h3", "", "Selected digest"), meta, actions);
    const status = makeEl("p", "hint");
    status.dataset.role = "digest-status";
    status.setAttribute("role", "status");
    status.setAttribute("aria-live", "polite");
    const body = makeEl("div", "message-summary-text");
    body.dataset.role = "digest-body";
    const controls = makeEl("div", "message-summary-controls");
    controls.dataset.role = "digest-controls";
    card.append(head, status, body, controls);
    return card;
  }

  function place(layout, node) {
    const card = node || document.getElementById(CARD_ID);
    if (!card) return;
    const host = document.getElementById(layout === "window" ? "messages" : "reader-area");
    const anchor = document.getElementById(layout === "window" ? "message-list" : "reader");
    if (!host) return;
    if (card.parentElement !== host || (anchor && card.nextElementSibling !== anchor)) {
      if (anchor && anchor.parentElement === host) host.insertBefore(card, anchor);
      else host.appendChild(card);
    }
  }

  function render() {
    if (!state) return;
    const card = ensureCard();
    place(typeof state.getLayout === "function" ? state.getLayout() : state.layout, card);
    const count = state.coverage ? state.coverage.messages : state.items.length;
    const truncated = state.coverage ? state.coverage.truncated : 0;
    card.querySelector('[data-role="digest-meta"]').textContent = truncated > 0
      ? `${count} messages · ${truncated} shortened`
      : `${count} messages`;
    card.querySelector('[data-action="digest-cancel"]').hidden = !state.pending;
    card.querySelector('[data-action="digest-dismiss"]').hidden = state.pending;
    const status = card.querySelector('[data-role="digest-status"]');
    status.className = state.error ? "hint error" : "hint";
    status.textContent = state.status || "";

    const body = card.querySelector('[data-role="digest-body"]');
    body.replaceChildren();
    if (state.digest && state.sourcesByIndex) {
      body.appendChild(makeEl("p", "message-summary-main", state.digest.mainPoint));
      const list = makeEl("ul", "selection-digest-bullets");
      for (const bullet of state.digest.bullets) {
        const li = document.createElement("li");
        li.appendChild(document.createTextNode(bullet.text + " "));
        for (const idx of bullet.sources) {
          const src = state.sourcesByIndex.get(idx);
          if (!src) continue;
          const label = `#${src.index} ${clipLabel(src.from, 20, "Unknown")} · ${clipLabel(src.subject, 24, "(no subject)")}`;
          const chip = makeEl("button", "ghost selection-digest-link", label);
          chip.type = "button";
          chip.title = `Open message: ${src.subject || "(no subject)"}`;
          chip.addEventListener("click", () => state?.onOpenSource?.(src));
          li.appendChild(chip);
        }
        list.appendChild(li);
      }
      body.appendChild(list);
    }

    const controls = card.querySelector('[data-role="digest-controls"]');
    controls.replaceChildren();
    if (state.needsSettings && typeof state.onOpenAiSettings === "function") {
      const btn = makeEl("button", "ghost", "Review AI settings");
      btn.type = "button";
      btn.addEventListener("click", () => state?.onOpenAiSettings?.());
      controls.appendChild(btn);
    }
    card.hidden = false;
  }

  function sendCancel(current) {
    if (!current || !current.pending || current.cancelSent) return;
    current.cancelSent = true;
    current.call("mail:cancelSummary", { reqId: current.reqId }).catch(() => {});
  }

  function cancel() {
    if (!state?.pending) return;
    sendCancel(state);
    Object.assign(state, { pending: false, status: "Digest cancelled.", error: false, needsSettings: false });
    render();
  }

  function dismiss() {
    if (state?.pending) sendCancel(state);
    state = null;
    const card = document.getElementById(CARD_ID);
    if (!card) return;
    card.hidden = true;
    card.querySelector('[data-role="digest-body"]')?.replaceChildren();
    card.querySelector('[data-role="digest-controls"]')?.replaceChildren();
  }

  function pruneRemovedAccounts(validAccountIds) {
    if (!state || !Array.isArray(validAccountIds)) return;
    const valid = new Set(validAccountIds.map(String));
    if (state.items.some(item => item.accountId !== LOCAL_ACCOUNT_ID && !valid.has(String(item.accountId)))) {
      dismiss();
    }
  }

  async function start(messages, deps) {
    if (disabledReason(messages, deps.selection)) return;
    if (state?.pending) sendCancel(state);
    const items = messages.map(row => {
      const id = typeof deps.bodyIdentity === "function" ? deps.bodyIdentity(row) : null;
      return {
        accountId: String(id ? id.accountId : row.accountId),
        emailId: String(id ? id.id : row.id),
        bodyEpoch: id ? id.bodyEpoch : (Number.isSafeInteger(row.bodyEpoch) ? row.bodyEpoch : 0),
      };
    });
    const reqId = typeof deps.newReqId === "function" ? deps.newReqId() : makeReqId();
    const current = {
      reqId, items, call: deps.call, layout: deps.layout, getLayout: deps.getLayout,
      onOpenSource: deps.onOpenSource, onOpenAiSettings: deps.onOpenAiSettings,
      pending: true, cancelSent: false, status: `Summarizing ${items.length} selected messages…`,
      error: false, needsSettings: false, digest: null, sourcesByIndex: null, coverage: null,
    };
    state = current;
    render();
    document.getElementById(CARD_ID)?.querySelector('[data-action="digest-cancel"]')?.focus();
    try {
      const data = await deps.call("mail:summarizeEmail", { mode: "multi", reqId, items });
      if (state !== current || !current.pending) return;
      if (!data || data.reqId !== reqId || !data.digest || !Array.isArray(data.sources)) {
        throw new Error("The AI returned an invalid digest. Try summarizing again.");
      }
      const map = new Map();
      for (const src of data.sources) {
        if (src && Number.isInteger(src.index) && src.index >= 1 && src.index <= items.length) map.set(src.index, src);
      }
      Object.assign(current, {
        pending: false, status: "", digest: data.digest, sourcesByIndex: map,
        coverage: data.coverage || { messages: items.length, truncated: 0 },
      });
      render();
    } catch (error) {
      if (state !== current || !current.pending) return;
      const msg = error instanceof Error ? error.message : String(error);
      current.pending = false;
      if (error?.code === "summary-cancelled") Object.assign(current, { status: "Digest cancelled.", error: false });
      else Object.assign(current, {
        status: msg, error: true,
        needsSettings: Boolean(error?.code === "ai-unconfigured" || error?.code === "ai-consent-required" || /Settings\s*[→>-]+\s*AI|AI data use|AI connection|API key|ChatGPT/i.test(msg)),
      });
      render();
    }
  }

  window.morrowSelectionDigest = {
    MIN_ITEMS, MAX_ITEMS, disabledReason, start, cancel, dismiss, place, pruneRemovedAccounts,
  };
})();
